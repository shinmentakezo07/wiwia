//! Port of `HealthHealer` from `wiwi/core/recovery.py` (lines 318–673).
//!
//! Background service that probes sick keys (`cooling` / `invalid`) and cooled
//! deployments with a 1-token completion built through the adapter seam
//! (`fresh_adapter` -> `encode_request` -> `build_request_url` -> POST) on the
//! healer's own short-timeout `reqwest` client — no RequestContext, no retries,
//! no rate-limit or billing interaction, no client-request rewriting.
//! Restores enter probation (`ProviderKey::mark_recovered` /
//! `Deployment::mark_recovered`) and graduate on real gateway successes.

use std::collections::{HashMap, HashSet};
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use indexmap::IndexMap;
use parking_lot::Mutex;
use serde_json::{Map, Value};
use tokio::sync::{Mutex as AsyncMutex, Semaphore};
use tokio::task::JoinHandle;
use tracing::{debug, error, info, warn};
use wiwi_config::models::HealerSettings;
use wiwi_providers::base::{build_request_url, error_from_provider_status, ProviderKeyRef};
use wiwi_providers::fresh_adapter;
use wiwi_providers::registry::UNFRAMED_STREAM_PROVIDERS;
pub use wiwi_recovery::ProbeVerdict;
use wiwi_recovery::{
    parse_retry_after, probe_request, probe_verdict, MODEL_BAD_DEAD_STREAK, PROBE_CONCURRENCY,
};
use wiwi_router::router::Router;
use wiwi_router::{monotonic, Deployment, ProviderAccount, ProviderKey};

/// `_log_proxy(level, message)` — called from `_announce` as
/// `("info", message)`. Callback panics are caught (announce is best-effort).
pub type HealerLogProxy = Arc<dyn Fn(&str, &str) + Send + Sync>;

type KeyId = (String, String); // (provider_name, key_label)
type DepId = (String, String, String); // (group, provider_name, model_id)
type PairKey = (String, String, String); // (group, provider_name, key_label)

#[derive(Debug, Default, Clone, Copy)]
struct TargetState {
    streak: i64,     // consecutive healthy probes
    last_probe: f64, // monotonic timestamp of last probe
}

/// Per-target probe circuit on the monotonic clock (`CircuitBreaker` with
/// `clock=time.monotonic` in Python). `wiwi_recovery::CircuitBreaker` is keyed
/// by a flat `String` and has no `prune` method, so the healer keeps its own
/// tuple-keyed circuits and prunes removed keys/deployments exactly as Python
/// does. The healer never calls `mark_dead` (AUDIT #537).
#[derive(Debug, Default, Clone, Copy)]
struct ProbeCircuit {
    streak: i64,
    until: f64,
}

impl ProbeCircuit {
    fn trip(&mut self, base_s: f64, cap_s: f64, now: f64) {
        self.streak += 1;
        let exp_n = (self.streak - 1).max(0);
        let exp = if exp_n > 1024 {
            f64::INFINITY
        } else {
            base_s * 2f64.powi(exp_n as i32)
        };
        self.until = now + cap_s.min(exp);
    }

    fn blocked(&self, now: f64) -> bool {
        now < self.until
    }
}

#[derive(Default)]
struct HealerState {
    key_targets: HashMap<KeyId, TargetState>,
    dep_targets: HashMap<DepId, TargetState>,
    key_circuits: HashMap<KeyId, ProbeCircuit>,
    dep_circuits: HashMap<DepId, ProbeCircuit>,
}

pub struct HealthHealer {
    router: Arc<Router>,
    settings: HealerSettings,
    log_proxy: HealerLogProxy,
    state: Mutex<HealerState>,
    client: Mutex<Option<reqwest::Client>>,
    stopped: AtomicBool,
    task: AsyncMutex<Option<JoinHandle<()>>>,
}

impl HealthHealer {
    pub fn new(
        router: Arc<Router>,
        settings: HealerSettings,
        log_proxy: Option<HealerLogProxy>,
    ) -> Self {
        HealthHealer {
            router,
            settings,
            log_proxy: log_proxy.unwrap_or_else(|| Arc::new(|_, _| {})),
            state: Mutex::new(HealerState::default()),
            client: Mutex::new(None),
            stopped: AtomicBool::new(false),
            task: AsyncMutex::new(None),
        }
    }

    pub fn from_router(router: Arc<Router>, settings: HealerSettings) -> Arc<Self> {
        Arc::new(Self::new(router, settings, None))
    }

    // -- lifecycle -----------------------------------------------------------

    /// Start the background sweep task. Idempotent; no-op when disabled or
    /// already running. After `stop()` completes the service can be started
    /// again (matches Python `_stop.clear()` + `create_task`).
    pub fn start(self: &Arc<Self>) {
        if !self.settings.enabled {
            return;
        }
        let mut guard = match self.task.try_lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        if guard.as_ref().is_some_and(|h| !h.is_finished()) {
            return;
        }
        if let Some(old) = guard.take() {
            old.abort();
        }
        self.stopped.store(false, Ordering::SeqCst);
        let this = self.clone();
        *guard = Some(tokio::spawn(async move {
            this.run().await;
        }));
    }

    /// Idempotent cancel/abort + await handle, then drop client state.
    pub async fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        let handle = self.task.lock().await.take();
        if let Some(h) = handle {
            h.abort();
            let _ = h.await;
        }
        self.client.lock().take();
    }

    pub fn is_running(&self) -> bool {
        self.task
            .try_lock()
            .ok()
            .and_then(|g| g.as_ref().map(|h| !h.is_finished()))
            .unwrap_or(false)
    }

    async fn run(&self) {
        // Settle at startup (`asyncio.sleep(self._s.tick_s)`); guard non-positive
        // / non-finite `tick_s` so a bad config can never busy-spin.
        let tick = self.tick_duration();
        tokio::time::sleep(tick).await;
        while !self.stopped.load(Ordering::SeqCst) {
            if AssertUnwindSafe(self.sweep()).catch_unwind().await.is_err() {
                error!("healer_sweep_error");
            }
            if self.stopped.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(tick).await;
        }
    }

    fn tick_duration(&self) -> Duration {
        let t = self.settings.tick_s;
        if t.is_finite() && t > 0.0 {
            Duration::from_secs_f64(t)
        } else {
            Duration::from_millis(10)
        }
    }

    // -- sweep ---------------------------------------------------------------

    /// One probe pass over filtered candidates. Returns probes issued
    /// (`len(batch)` before execution, matching Python `_sweep`).
    pub async fn sweep(&self) -> usize {
        let mut batch = self.collect_pairs();
        let cap = self.settings.max_probes_per_sweep.max(0) as usize;
        batch.truncate(batch.len().min(cap));
        if batch.is_empty() {
            return 0;
        }
        let issued = batch.len();
        let sem = Arc::new(Semaphore::new(PROBE_CONCURRENCY));
        let mut groups: IndexMap<DepId, Vec<(Arc<Deployment>, ProviderKey)>> = IndexMap::new();
        for (dep, key) in batch {
            let did: DepId = (
                dep.group.clone(),
                dep.provider.name.clone(),
                dep.model_id.clone(),
            );
            groups.entry(did).or_default().push((dep, key));
        }

        let runs = groups.into_iter().map(|(did, pairs)| {
            let sem = sem.clone();
            async move {
                // `credited` in Python is a shared set, but each `did` is
                // processed by exactly one group task, so a local flag per
                // group is identical without cross-task locking.
                let mut credited = false;
                for (dep, key) in pairs {
                    let permit = match sem.clone().acquire_owned().await {
                        Ok(p) => p,
                        Err(_) => break,
                    };
                    let credit_dep = !credited;
                    credited = true;
                    let outcome = AssertUnwindSafe(self.probe_pair(&dep, &key, credit_dep))
                        .catch_unwind()
                        .await;
                    drop(permit);
                    let err_msg = match outcome {
                        Ok(Ok(())) => None,
                        Ok(Err(e)) => Some(e),
                        Err(_) => Some("panic in probe_pair".to_string()),
                    };
                    if let Some(e) = err_msg {
                        // Give the deployment's restore credit back so a
                        // sibling in this group can still earn it this sweep.
                        credited = false;
                        warn!(
                            deployment = %format!("{}/{}", did.0, did.2),
                            provider = %did.1,
                            key = %key.label,
                            detail = %e.chars().take(200).collect::<String>(),
                            "healer_probe_error"
                        );
                    }
                }
            }
        });
        futures::future::join_all(runs).await;
        issued
    }

    fn collect_pairs(&self) -> Vec<(Arc<Deployment>, ProviderKey)> {
        // Monotonic `time.monotonic()` scale shared with `cooldown_until` on
        // both keys and deployments.
        let now = monotonic();
        let groups = self.router.groups_snapshot();
        let mut all_deps: Vec<Arc<Deployment>> = Vec::new();
        let mut deps_by_provider: IndexMap<String, Vec<Arc<Deployment>>> = IndexMap::new();
        for (_gname, deps) in groups {
            for d in deps {
                deps_by_provider
                    .entry(d.provider.name.clone())
                    .or_default()
                    .push(d.clone());
                all_deps.push(d);
            }
        }

        let mut valid_keys: HashSet<KeyId> = HashSet::new();
        for acct in self.router.providers_snapshot() {
            for k in acct.keys() {
                valid_keys.insert((acct.name.clone(), k.label));
            }
        }
        let valid_deps: HashSet<DepId> = all_deps
            .iter()
            .map(|d| (d.group.clone(), d.provider.name.clone(), d.model_id.clone()))
            .collect();

        {
            let st = &mut *self.state.lock();
            st.key_circuits.retain(|k, _| valid_keys.contains(k));
            st.dep_circuits.retain(|d, _| valid_deps.contains(d));
            st.key_targets.retain(|k, _| valid_keys.contains(k));
            st.dep_targets.retain(|d, _| valid_deps.contains(d));
        }

        let mut pairs: Vec<(Arc<Deployment>, ProviderKey)> = Vec::new();
        let mut seen: HashSet<PairKey> = HashSet::new();
        let min_interval = self.settings.min_probe_interval_s;

        let ok_key = |kid: &KeyId| -> bool {
            let st = self.state.lock();
            let s = &*st;
            if s.key_circuits.get(kid).is_some_and(|c| c.blocked(now)) {
                return false;
            }
            s.key_targets
                .get(kid)
                .is_none_or(|t| now - t.last_probe >= min_interval)
        };
        let ok_dep = |did: &DepId| -> bool {
            let st = self.state.lock();
            let s = &*st;
            if s.dep_circuits.get(did).is_some_and(|c| c.blocked(now)) {
                return false;
            }
            s.dep_targets
                .get(did)
                .is_none_or(|t| now - t.last_probe >= min_interval)
        };

        for (pname, pdeps) in &deps_by_provider {
            let Some(acct) = self.router.provider(pname) else {
                continue;
            };
            let Some(first_dep) = pdeps.first() else {
                continue;
            };
            for k in acct.keys() {
                if !k.enabled {
                    continue; // admin-disabled: never probed, never restored
                }
                if k.status != "cooling" && k.status != "invalid" {
                    continue;
                }
                if k.status == "cooling" && now >= k.cooldown_until {
                    continue; // recover() handles natural expiry
                }
                if !ok_key(&(pname.clone(), k.label.clone())) {
                    continue;
                }
                let ident: PairKey = (first_dep.group.clone(), pname.clone(), k.label.clone());
                if !seen.insert(ident) {
                    continue;
                }
                pairs.push((first_dep.clone(), k));
            }
        }

        for dep in &all_deps {
            if now >= dep.cooldown_until() {
                continue;
            }
            let Some(key) = dep.provider.keys().into_iter().find(|k| k.available()) else {
                continue;
            };
            let did: DepId = (
                dep.group.clone(),
                dep.provider.name.clone(),
                dep.model_id.clone(),
            );
            if !ok_dep(&did) {
                continue;
            }
            let ident: PairKey = (
                dep.group.clone(),
                dep.provider.name.clone(),
                key.label.clone(),
            );
            if !seen.insert(ident) {
                continue;
            }
            pairs.push((dep.clone(), key));
        }

        pairs
    }

    // -- probe + verdict -----------------------------------------------------

    async fn probe_pair(
        &self,
        dep: &Arc<Deployment>,
        key: &ProviderKey,
        credit_dep: bool,
    ) -> Result<(), String> {
        let (verdict, detail, retry_after) = self.probe(dep, key).await?;
        let now = monotonic();
        let kid: KeyId = (dep.provider.name.clone(), key.label.clone());
        let did: DepId = (
            dep.group.clone(),
            dep.provider.name.clone(),
            dep.model_id.clone(),
        );

        {
            let s = &mut *self.state.lock();
            s.key_targets.entry(kid.clone()).or_default().last_probe = now;
            s.dep_targets.entry(did.clone()).or_default().last_probe = now;
        }

        if verdict == ProbeVerdict::AliveThrottled {
            // Alive but exhausted: extend the key's cooling per retry_after.
            // Never counts as a probe failure — streaks and circuits untouched.
            self.extend_cooling(&dep.provider, &key.label, retry_after);
            info!(
                provider = %dep.provider.name,
                key = %key.label,
                group = %dep.group,
                retry_after = ?retry_after,
                "healer_probe_throttled"
            );
            return Ok(());
        }

        if verdict == ProbeVerdict::Healthy {
            let (key_streak, dep_streak_log) = {
                let s = &mut *self.state.lock();
                let kst = s.key_targets.entry(kid.clone()).or_default();
                kst.streak += 1;
                let kst_streak = kst.streak;
                let dst = s.dep_targets.entry(did.clone()).or_default();
                if now < dep.cooldown_until() {
                    if credit_dep {
                        dst.streak += 1;
                    }
                } else {
                    // A healthy probe while the deployment is NOT cooling must
                    // not carry a restore streak into a future cooldown.
                    dst.streak = 0;
                }
                (kst_streak, dst.streak)
            };
            info!(
                provider = %dep.provider.name,
                key = %key.label,
                group = %dep.group,
                key_streak,
                dep_streak = dep_streak_log,
                "healer_probe_ok"
            );
            self.maybe_restore_key(dep, &kid);

            let dep_restored = {
                let s = &mut *self.state.lock();
                let dst = s.dep_targets.entry(did.clone()).or_default();
                if dst.streak >= self.settings.probes_to_restore && now < dep.cooldown_until() {
                    dst.streak = 0;
                    s.dep_circuits.remove(&did);
                    true
                } else {
                    false
                }
            };
            if dep_restored {
                dep.mark_recovered();
                self.announce(&format!(
                    "healer restored deployment '{}/{}' (probation)",
                    dep.group, dep.model_id
                ));
            }
            return Ok(());
        }

        let model_bad_streak: i64 = {
            let s = &mut *self.state.lock();
            if verdict != ProbeVerdict::CredsValidModelBad {
                s.key_targets.entry(kid.clone()).or_default().streak = 0;
            }
            if credit_dep || now >= dep.cooldown_until() {
                s.dep_targets.entry(did.clone()).or_default().streak = 0;
            }
            match verdict {
                ProbeVerdict::CredsRejected => {
                    s.key_circuits.entry(kid.clone()).or_default().trip(
                        self.settings.probe_backoff_base_s,
                        self.settings.probe_backoff_cap_s,
                        now,
                    );
                    0
                }
                ProbeVerdict::CredsValidModelBad => {
                    s.key_targets.entry(kid.clone()).or_default().streak = 0;
                    if credit_dep {
                        let c = s.dep_circuits.entry(did.clone()).or_default();
                        c.trip(
                            self.settings.probe_backoff_base_s,
                            self.settings.probe_backoff_cap_s,
                            now,
                        );
                        c.streak
                    } else {
                        0
                    }
                }
                ProbeVerdict::Unreachable => {
                    if credit_dep {
                        s.dep_circuits.entry(did.clone()).or_default().trip(
                            self.settings.probe_backoff_base_s,
                            self.settings.probe_backoff_cap_s,
                            now,
                        );
                    }
                    0
                }
                _ => 0,
            }
        };

        match verdict {
            ProbeVerdict::CredsRejected => {
                warn!(
                    provider = %dep.provider.name,
                    key = %key.label,
                    detail = %detail,
                    "healer_probe_creds_rejected"
                );
            }
            ProbeVerdict::CredsValidModelBad => {
                if credit_dep && model_bad_streak >= MODEL_BAD_DEAD_STREAK {
                    // AUDIT #537: keep escalating the (capped) circuit instead
                    // of `mark_dead` so a model that comes back is re-probed
                    // once `probe_backoff_cap_s` elapses.
                    error!(
                        provider = %dep.provider.name,
                        group = %dep.group,
                        model = %dep.model_id,
                        detail = %detail,
                        streak = model_bad_streak,
                        "healer_deployment_model_bad"
                    );
                    return Ok(());
                }
                warn!(
                    provider = %dep.provider.name,
                    key = %key.label,
                    group = %dep.group,
                    detail = %detail,
                    "healer_probe_model_bad"
                );
            }
            _ => {
                warn!(
                    provider = %dep.provider.name,
                    key = %key.label,
                    group = %dep.group,
                    detail = %detail,
                    "healer_probe_fail"
                );
            }
        }
        Ok(())
    }

    fn maybe_restore_key(&self, dep: &Deployment, kid: &KeyId) {
        let due = {
            let s = self.state.lock();
            s.key_targets
                .get(kid)
                .is_some_and(|t| t.streak >= self.settings.probes_to_restore)
        };
        if !due {
            return;
        }
        let mut restored = false;
        dep.provider.update_key(&kid.1, |k| {
            if k.status == "cooling" || k.status == "invalid" {
                k.mark_recovered();
                restored = true;
            }
        });
        if !restored {
            return; // already serving (e.g. probation): nothing to restore
        }
        {
            let s = &mut *self.state.lock();
            if let Some(t) = s.key_targets.get_mut(kid) {
                t.streak = 0;
            }
            s.key_circuits.remove(kid);
        }
        self.announce(&format!(
            "healer restored key '{}' on provider '{}' (probation)",
            kid.1, dep.provider.name
        ));
    }

    /// Keep/extend a cooling window per upstream `retry_after` (never shortens
    /// the remaining window; caps at 300s).
    fn extend_cooling(&self, provider: &ProviderAccount, label: &str, retry_after: Option<f64>) {
        let now = monotonic();
        provider.update_key(label, |k| {
            let remaining = (k.cooldown_until - now).max(0.0);
            // Python `retry_after or 30.0`: an explicit 0.0 is falsy -> 30.0.
            let ra = retry_after.filter(|r| *r != 0.0).unwrap_or(30.0);
            let window = remaining.max(ra.clamp(1.0, 300.0));
            k.mark_cooling(window);
        });
    }

    /// One 1-token completion. Returns `(verdict, detail, retry_after)`, or
    /// `Err` on pre-flight failure (adapter lookup) outside the transport
    /// `try` — matching Python so `_sweep` releases `credit_dep` for those.
    async fn probe(
        &self,
        dep: &Deployment,
        key: &ProviderKey,
    ) -> Result<(ProbeVerdict, String, Option<f64>), String> {
        let mut adapter = fresh_adapter(&dep.provider.provider_type).ok_or_else(|| {
            format!(
                "no adapter for provider type '{}'",
                dep.provider.provider_type
            )
        })?;
        let stream = adapter.force_stream();
        let key_ref = ProviderKeyRef::new(key.label.clone(), key.secret.clone());
        let mut params: Map<String, Value> = Map::new();
        params.insert(
            "max_tokens".to_string(),
            Value::from(wiwi_recovery::PROBE_MAX_TOKENS),
        );
        params.insert("extra_body".to_string(), Value::Object(Map::new()));
        params.insert("drop_params".to_string(), Value::Bool(true));
        params.insert(
            "provider_type".to_string(),
            Value::String(dep.provider.provider_type.clone()),
        );

        let ir_req = probe_request(stream, &dep.model_id);
        let body = adapter.encode_request(&ir_req, &dep.model_id, &params);
        let url = build_request_url(
            adapter.as_ref(),
            &dep.provider.base_url,
            &dep.model_id,
            &dep.provider.provider_type,
            stream,
            &key_ref,
        );
        let mut headers: HashMap<String, String> = adapter.headers(&key_ref);
        for (k, v) in &dep.provider.extra_headers {
            headers.insert(k.clone(), v.clone());
        }
        for (k, v) in &dep.extra_headers {
            headers.insert(k.clone(), v.clone());
        }
        let header_map = to_header_map(&headers);

        let client = self.http_client();
        let timeout =
            if self.settings.probe_timeout_s.is_finite() && self.settings.probe_timeout_s > 0.0 {
                self.settings.probe_timeout_s
            } else {
                0.001
            };
        let resp = client
            .post(&url)
            .headers(header_map)
            .json(&Value::Object(body))
            .timeout(Duration::from_secs_f64(timeout))
            .send()
            .await;
        let resp = match resp {
            Ok(r) => r,
            Err(e) => {
                let kind = if e.is_timeout() {
                    "TimeoutException"
                } else if e.is_connect() {
                    "ConnectError"
                } else {
                    "TransportError"
                };
                return Ok((ProbeVerdict::Unreachable, format!("{kind}: {e}"), None));
            }
        };

        let status = resp.status().as_u16();
        let ra = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| parse_retry_after(Some(s)));
        // Python reads `resp.content` even on 200 (AUDIT #96 / #269): a 200
        // carrying a business-error envelope is NOT healthy. Dropping/reading
        // through reqwest closes the response body cleanly.
        let bytes = match resp.bytes().await {
            Ok(b) => b,
            Err(e) => {
                return Ok((
                    ProbeVerdict::Unreachable,
                    format!("body read error: {e}"),
                    None,
                ));
            }
        };

        if status == 200 {
            let allow_unframed =
                UNFRAMED_STREAM_PROVIDERS.contains(&dep.provider.provider_type.as_str());
            let verdict = probe_verdict(Some(200), Some(&bytes), allow_unframed);
            if verdict == ProbeVerdict::Healthy {
                return Ok((ProbeVerdict::Healthy, String::new(), None));
            }
            return Ok((verdict, "error envelope in 200 body".to_string(), None));
        }

        let body_text = String::from_utf8_lossy(&bytes);
        let err = error_from_provider_status(status, &body_text, &dep.provider.name);
        let mut detail = match ra {
            Some(ra) => format!("retry_after={ra:?}"),
            None => err.message,
        };
        if let Some(ut) = err.upstream_type {
            detail = format!("{ut}: {detail}");
        }
        let verdict = probe_verdict(Some(status), Some(&bytes), false);
        Ok((verdict, detail, ra))
    }

    fn http_client(&self) -> reqwest::Client {
        if let Some(c) = self.client.lock().as_ref() {
            return c.clone();
        }
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .build()
            .unwrap_or_default();
        let mut guard = self.client.lock();
        if let Some(c) = guard.as_ref() {
            return c.clone();
        }
        *guard = Some(client.clone());
        client
    }

    fn announce(&self, message: &str) {
        info!(message = %message, "healer_restored");
        let f = &self.log_proxy;
        let res = std::panic::catch_unwind(AssertUnwindSafe(|| f("info", message)));
        if res.is_err() {
            debug!("healer_announce_failed");
        }
    }
}

fn to_header_map(headers: &HashMap<String, String>) -> reqwest::header::HeaderMap {
    let mut map = reqwest::header::HeaderMap::new();
    for (k, v) in headers {
        let name = match reqwest::header::HeaderName::from_bytes(k.as_bytes()) {
            Ok(n) => n,
            Err(_) => continue,
        };
        let value = match reqwest::header::HeaderValue::from_str(v) {
            Ok(v) => v,
            Err(_) => continue,
        };
        map.insert(name, value);
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use wiwi_config::models::StringMap;
    use wiwi_config::WiwiConfig;

    #[derive(Clone)]
    struct Canned {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    impl Canned {
        fn json(status: u16, body: &str) -> Self {
            Canned {
                status,
                headers: vec![("Content-Type".to_string(), "application/json".to_string())],
                body: body.as_bytes().to_vec(),
            }
        }
    }

    struct TestServer {
        base_url: String,
        canned: Arc<Mutex<Canned>>,
        hits: Arc<AtomicUsize>,
        last_bodies: Arc<Mutex<Vec<String>>>,
        task: JoinHandle<()>,
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    async fn start_canned_server(canned: Canned) -> TestServer {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let canned = Arc::new(Mutex::new(canned));
        let hits = Arc::new(AtomicUsize::new(0));
        let last_bodies = Arc::new(Mutex::new(Vec::new()));
        let canned_t = canned.clone();
        let hits_t = hits.clone();
        let bodies_t = last_bodies.clone();

        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let canned = canned_t.clone();
                let hits = hits_t.clone();
                let bodies = bodies_t.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 2048];
                    let body_start = loop {
                        let n = match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&chunk[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos + 4;
                        }
                        if buf.len() > 65_536 {
                            return;
                        }
                    };
                    let header_text = String::from_utf8_lossy(&buf[..body_start]);
                    let mut content_len = 0usize;
                    for line in header_text.lines() {
                        if let Some((k, v)) = line.split_once(':') {
                            if k.eq_ignore_ascii_case("content-length") {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    while buf.len() < body_start + content_len {
                        let n = match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&chunk[..n]);
                    }
                    hits.fetch_add(1, Ordering::SeqCst);
                    bodies.lock().push(
                        String::from_utf8_lossy(
                            &buf[body_start..buf.len().min(body_start + content_len)],
                        )
                        .into_owned(),
                    );

                    let c = canned.lock().clone();
                    let reason = match c.status {
                        200 => "OK",
                        400 => "Bad Request",
                        401 => "Unauthorized",
                        404 => "Not Found",
                        429 => "Too Many Requests",
                        503 => "Service Unavailable",
                        _ => "Status",
                    };
                    let mut resp = format!(
                        "HTTP/1.1 {} {}\r\nContent-Length: {}\r\nConnection: close\r\n",
                        c.status,
                        reason,
                        c.body.len()
                    );
                    for (k, v) in &c.headers {
                        resp.push_str(&format!("{k}: {v}\r\n"));
                    }
                    resp.push_str("\r\n");
                    let mut full = resp.into_bytes();
                    full.extend_from_slice(&c.body);
                    let _ = stream.write_all(&full).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        TestServer {
            base_url: format!("http://{addr}"),
            canned,
            hits,
            last_bodies,
            task,
        }
    }

    fn ok_body() -> Canned {
        Canned::json(
            200,
            r#"{"id":"x","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#,
        )
    }

    fn test_settings() -> HealerSettings {
        HealerSettings {
            enabled: true,
            tick_s: 0.05,
            probe_timeout_s: 3.0,
            max_probes_per_sweep: 50,
            min_probe_interval_s: 0.0,
            probe_backoff_base_s: 60.0,
            probe_backoff_cap_s: 600.0,
            probes_to_restore: 2,
            probation_weight: 0.5,
        }
    }

    fn make_router() -> Arc<Router> {
        Arc::new(Router::new(&WiwiConfig::default()).unwrap())
    }

    fn add_provider(
        router: &Router,
        name: &str,
        provider_type: &str,
        base_url: &str,
        keys: Vec<ProviderKey>,
    ) -> Arc<ProviderAccount> {
        let acct = Arc::new(ProviderAccount::new(
            name,
            provider_type,
            base_url,
            10.0,
            HashMap::new(),
            true,
            true,
            keys,
            None,
        ));
        router.upsert_provider(acct.clone());
        acct
    }

    #[test]
    fn extend_cooling_treats_zero_retry_after_as_30s_default() {
        let router = make_router();
        let acct = add_provider(
            &router,
            "p1",
            "openai",
            "http://127.0.0.1:1",
            vec![ProviderKey::new("k1", "sk", 1, true)],
        );
        let healer = HealthHealer::from_router(router, HealerSettings::default());
        healer.extend_cooling(&acct, "k1", Some(0.0));
        acct.update_key("k1", |k| {
            let remaining = k.cooldown_until - monotonic();
            assert!(
                remaining > 28.0 && remaining <= 30.5,
                "retry_after=0 should cool for ~30s, got {remaining}"
            );
        });
        healer.extend_cooling(&acct, "k1", Some(500.0));
        acct.update_key("k1", |k| {
            let remaining = k.cooldown_until - monotonic();
            assert!(remaining > 295.0 && remaining <= 300.5, "{remaining}");
        });
    }

    fn add_dep(
        router: &Router,
        group: &str,
        acct: &Arc<ProviderAccount>,
        model: &str,
    ) -> Arc<Deployment> {
        let dep = Arc::new(Deployment::new(
            group,
            acct.clone(),
            model,
            1,
            None,
            None,
            None,
            None,
            StringMap::new(),
            Map::new(),
            false,
            None,
            false,
            None,
        ));
        router.add_deployment(dep.clone());
        dep
    }

    fn cooling_key(label: &str, seconds: f64) -> ProviderKey {
        let mut k = ProviderKey::new(label, format!("sk-{label}"), 1, true);
        k.mark_cooling(seconds);
        k
    }

    #[tokio::test]
    async fn start_disabled_is_noop_and_sweep_zero_on_empty_router() {
        let router = make_router();
        let mut s = test_settings();
        s.enabled = false;
        let healer = Arc::new(HealthHealer::new(router, s, None));
        healer.start();
        healer.start();
        assert!(!healer.is_running());
        assert!(healer.task.lock().await.is_none());
        assert_eq!(healer.sweep().await, 0);
        healer.stop().await;
        healer.stop().await;
        assert!(!healer.is_running());
    }

    #[tokio::test]
    async fn start_stop_are_idempotent() {
        let router = make_router();
        let healer = HealthHealer::from_router(router, test_settings());
        healer.start();
        assert!(healer.is_running());
        healer.start(); // second start must not replace the running task
        assert!(healer.is_running());
        healer.stop().await;
        assert!(!healer.is_running());
        healer.stop().await; // second stop must not panic or hang
                             // Restart after stop works too.
        healer.start();
        assert!(healer.is_running());
        healer.stop().await;
    }

    #[tokio::test]
    async fn verdict_classification_and_pair_outcomes() {
        let server = start_canned_server(ok_body()).await;
        let router = make_router();
        let acct = add_provider(
            &router,
            "p1",
            "openai",
            &server.base_url,
            vec![cooling_key("k1", 300.0)],
        );
        let dep = add_dep(&router, "g1", &acct, "model-x");
        dep.record_fail(1, 300.0);
        let key = acct.get_key("k1").unwrap();

        let mut s = test_settings();
        s.probes_to_restore = 2;
        let messages: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let m2 = messages.clone();
        let log_proxy: HealerLogProxy = Arc::new(move |level, msg| {
            assert_eq!(level, "info");
            m2.lock().push(msg.to_string());
        });
        let healer = Arc::new(HealthHealer::new(router, s, Some(log_proxy)));

        // 1. Healthy probes restore key + deployment into probation after 2.
        healer.probe_pair(&dep, &key, true).await.unwrap();
        {
            let bodies = server.last_bodies.lock();
            let sent: serde_json::Value = serde_json::from_str(&bodies[0]).unwrap();
            assert_eq!(sent["max_tokens"], 1);
            assert_eq!(sent["model"], "model-x");
            assert_eq!(sent["stream"], false);
        }
        assert_eq!(acct.get_key("k1").unwrap().status, "cooling");
        assert!(now_less_than(dep.cooldown_until()));
        healer.probe_pair(&dep, &key, true).await.unwrap();
        let k_after = acct.get_key("k1").unwrap();
        assert_eq!(k_after.status, "probation");
        assert_eq!(k_after.cooldown_until, 0.0);
        assert!(dep.probation());
        assert_eq!(dep.cooldown_until(), 0.0);
        assert_eq!(messages.lock().len(), 2);
        assert!(messages.lock()[0].contains("restored key 'k1'"));
        assert!(messages.lock()[1].contains("restored deployment 'g1/model-x'"));
        // Key circuit cleared on restore.
        assert!(!healer
            .state
            .lock()
            .key_circuits
            .contains_key(&("p1".to_string(), "k1".to_string())));

        // Reset to sick for failure verdict checks.
        acct.update_key("k1", |k| {
            k.mark_cooling(300.0);
        });
        dep.record_fail(1, 300.0);

        // 2. 200 error envelope -> Unreachable (not healthy), trips dep circuit
        // on credit_dep, key circuit untouched.
        *server.canned.lock() = Canned::json(200, r#"{"code": 1001, "msg": "session expired"}"#);
        let (v, _, _) = healer.probe(&dep, &key).await.unwrap();
        assert_eq!(v, ProbeVerdict::Unreachable);
        healer.probe_pair(&dep, &key, true).await.unwrap();
        {
            let st = healer.state.lock();
            assert!(st
                .dep_circuits
                .get(&("g1".into(), "p1".into(), "model-x".into()))
                .is_some_and(|c| c.streak >= 1));
            assert!(!st.key_circuits.contains_key(&("p1".into(), "k1".into())));
        }

        // 3. 401 -> CredsRejected: trips key circuit, resets key streak.
        *server.canned.lock() = Canned::json(401, r#"{"error":{"message":"bad key"}}"#);
        let (v, detail, _) = healer.probe(&dep, &key).await.unwrap();
        assert_eq!(v, ProbeVerdict::CredsRejected);
        assert!(!detail.is_empty());
        healer.probe_pair(&dep, &key, false).await.unwrap();
        assert_eq!(acct.get_key("k1").unwrap().status, "cooling");
        assert!(healer
            .state
            .lock()
            .key_circuits
            .get(&("p1".into(), "k1".into()))
            .is_some_and(|c| c.blocked(monotonic())));

        // 4. 429 with Retry-After -> AliveThrottled: extends cooling (capped
        // <= 300s window), never trips key circuit or resets healthy streak.
        server.canned.lock().headers = vec![
            ("Content-Type".into(), "application/json".into()),
            ("Retry-After".into(), "42".into()),
        ];
        server.canned.lock().status = 429;
        server.canned.lock().body = b"{\"error\":{\"message\":\"rate\"}}".to_vec();
        let (v, _, ra) = healer.probe(&dep, &key).await.unwrap();
        assert_eq!(v, ProbeVerdict::AliveThrottled);
        assert_eq!(ra, Some(42.0));
        // Record existing key circuit streak before throttled probe.
        let before_until = acct.get_key("k1").unwrap().cooldown_until;
        acct.update_key("k1", |k| {
            k.cooldown_until = monotonic() + 5.0;
        });
        healer.probe_pair(&dep, &key, true).await.unwrap();
        let ext = acct.get_key("k1").unwrap();
        assert_eq!(ext.status, "cooling");
        // Extended to ~42s, which is >= old remaining and <= now + 43.
        assert!(ext.cooldown_until >= before_until || ext.cooldown_until > monotonic() + 35.0);
        assert!(ext.cooldown_until <= monotonic() + 43.5);
        // retry_after None falls back to 30s, and never shortens remaining.
        healer.extend_cooling(&acct, "k1", None);
        let after_none = acct.get_key("k1").unwrap().cooldown_until;
        assert!(after_none >= ext.cooldown_until - 0.5);
        assert!(after_none <= monotonic() + 43.5);

        // 5. 400 model-not-found vs generic 400 both -> CredsValidModelBad;
        // escalation trips dep circuit (credit_dep) and NEVER mark_dead even
        // past MODEL_BAD_DEAD_STREAK.
        *server.canned.lock() = Canned::json(
            400,
            r#"{"error":{"message":"model not found: model-x","type":"invalid_request_error"}}"#,
        );
        let (v, _, _) = healer.probe(&dep, &key).await.unwrap();
        assert_eq!(v, ProbeVerdict::CredsValidModelBad);
        *server.canned.lock() = Canned::json(
            400,
            r#"{"error":{"message":"invalid temperature","type":"invalid_request_error"}}"#,
        );
        let (v, _, _) = healer.probe(&dep, &key).await.unwrap();
        assert_eq!(v, ProbeVerdict::CredsValidModelBad);

        // Clear key circuit so we can inspect dep circuit streak across sweeps.
        healer.state.lock().key_circuits.clear();
        healer.state.lock().dep_circuits.clear();
        for _ in 0..4 {
            healer.probe_pair(&dep, &key, true).await.unwrap();
        }
        {
            let st = healer.state.lock();
            let c = st
                .dep_circuits
                .get(&("g1".into(), "p1".into(), "model-x".into()))
                .expect("dep circuit tripped");
            assert_eq!(c.streak, 4);
            assert!(c.blocked(monotonic())); // blocked within backoff window
                                             // Credit_dep=false must NOT trip dep circuit further.
        }
        healer.probe_pair(&dep, &key, false).await.unwrap();
        assert_eq!(
            healer
                .state
                .lock()
                .dep_circuits
                .get(&("g1".into(), "p1".into(), "model-x".into()))
                .unwrap()
                .streak,
            4
        );

        // 6. 503 -> Unreachable.
        *server.canned.lock() = Canned::json(503, "upstream overloaded");
        let (v, _, _) = healer.probe(&dep, &key).await.unwrap();
        assert_eq!(v, ProbeVerdict::Unreachable);

        assert!(server.hits.load(Ordering::SeqCst) >= 15);
    }

    fn now_less_than(t: f64) -> bool {
        monotonic() < t
    }

    #[tokio::test]
    async fn collect_pairs_filters_dedups_and_sweep_caps_blast_radius() {
        let server = start_canned_server(ok_body()).await;
        let router = make_router();

        // p1: one sick key, one active key, one expired-cooldown key, one disabled key.
        let k_exp = cooling_key("k_expired", -10.0);
        let mut k_disabled = cooling_key("k_off", 300.0);
        k_disabled.enabled = false;
        let mut k_status_disabled = ProviderKey::new("k_disabled_status", "sk-x", 1, true);
        k_status_disabled.status = "disabled".to_string();
        let acct1 = add_provider(
            &router,
            "p1",
            "openai",
            &server.base_url,
            vec![
                cooling_key("k_sick", 300.0),
                ProviderKey::new("k_active", "sk-active", 1, true),
                k_exp,
                k_disabled,
                k_status_disabled,
            ],
        );
        let dep1 = add_dep(&router, "g1", &acct1, "m1");
        dep1.record_fail(1, 300.0); // dep cooling too

        // p2: healthy key, healthy deployment -> contributes nothing.
        let acct2 = add_provider(
            &router,
            "p2",
            "openai",
            &server.base_url,
            vec![ProviderKey::new("k_p2", "sk-p2", 1, true)],
        );
        add_dep(&router, "g2", &acct2, "m2");

        let mut s = test_settings();
        s.max_probes_per_sweep = 1; // blast radius cap
        let healer = Arc::new(HealthHealer::new(router.clone(), s, None));

        let pairs = healer.collect_pairs();
        // k_sick pairs with first dep of p1 (d1); cooled d1 pairs with first
        // available key (k_active). 2 candidates total.
        assert_eq!(pairs.len(), 2);
        assert_eq!(pairs[0].1.label, "k_sick");
        assert_eq!(pairs[0].0.group, "g1");
        assert_eq!(pairs[1].1.label, "k_active");

        // Sweep obeys max_probes_per_sweep = 1.
        assert_eq!(healer.sweep().await, 1);
        assert_eq!(server.hits.load(Ordering::SeqCst), 1);

        // min_probe_interval_s prevents immediate re-probe of k_sick even
        // with max_probes_per_sweep restored.
        let mut s2 = healer.settings.clone();
        s2.min_probe_interval_s = 3600.0;
        s2.max_probes_per_sweep = 50;
        let healer2 = Arc::new(HealthHealer::new(router.clone(), s2, None));
        assert_eq!(healer2.sweep().await, 2);
        assert_eq!(healer2.sweep().await, 0);
        assert_eq!(server.hits.load(Ordering::SeqCst), 3);

        // Circuit `blocked` filters out key tripped by 401 even with
        // min_probe_interval_s = 0 and circuit backoff window > 0.
        server.canned.lock().status = 401;
        server.canned.lock().body = b"{\"error\":{\"message\":\"nope\"}}".to_vec();
        let mut s3 = test_settings();
        s3.min_probe_interval_s = 0.0;
        let healer3 = Arc::new(HealthHealer::new(router.clone(), s3, None));
        assert_eq!(healer3.sweep().await, 2); // probes both pairs (401s)
                                              // Key circuit tripped for k_sick -> only 1 key-candidate remains next
                                              // sweep, and dep circuit not tripped by 401.
        assert_eq!(healer3.sweep().await, 1);

        // Admin removal prunes circuit and target state so nothing leaks or
        // lingers for removed labels.
        router.remove_deployments("g1", |_| true);
        assert!(healer3.collect_pairs().is_empty());
        assert!(healer3.state.lock().dep_targets.is_empty());
    }

    #[tokio::test]
    async fn model_bad_circuit_escalates_but_recovers_after_backoff() {
        let server =
            start_canned_server(Canned::json(404, r#"{"error":{"message":"no model"}}"#)).await;
        let router = make_router();
        let acct = add_provider(
            &router,
            "p1",
            "openai",
            &server.base_url,
            vec![cooling_key("k1", 300.0)],
        );
        let dep = add_dep(&router, "g1", &acct, "m-bad");
        dep.record_fail(1, 300.0);

        let mut s = test_settings();
        s.probe_backoff_base_s = 0.05; // short backoff so it expires fast
        s.probe_backoff_cap_s = 0.1;
        let healer = Arc::new(HealthHealer::new(router, s, None));

        // 4 consecutive sweeps all dispatch a probe on the cooling pair once
        // the tiny backoff window elapses — proving AUDIT #537 behavior (no
        // permanent `mark_dead` after MODEL_BAD_DEAD_STREAK).
        for _ in 0..4 {
            assert_eq!(healer.sweep().await, 1);
            tokio::time::sleep(Duration::from_millis(130)).await;
        }
        assert_eq!(server.hits.load(Ordering::SeqCst), 4);
        assert_eq!(
            healer
                .state
                .lock()
                .dep_circuits
                .get(&("g1".into(), "p1".into(), "m-bad".into()))
                .map(|c| c.streak),
            Some(4)
        );

        // Transport failure (server down / closed port) -> UNREACHABLE without
        // panicking, and detail is non-empty.
        let closed_router = make_router();
        let closed_acct = add_provider(
            &closed_router,
            "p_closed",
            "openai",
            "http://127.0.0.1:1",
            vec![cooling_key("kc", 300.0)],
        );
        let closed_dep = add_dep(&closed_router, "g_closed", &closed_acct, "mc");
        closed_dep.record_fail(1, 300.0);
        let h2 = HealthHealer::from_router(closed_router, test_settings());
        let kc = closed_acct.get_key("kc").unwrap();
        let (v, detail, ra) = h2.probe(&closed_dep, &kc).await.unwrap();
        assert_eq!(v, ProbeVerdict::Unreachable);
        assert!(!detail.is_empty());
        assert!(ra.is_none());
        let _ = &healer.log_proxy;
    }
}
