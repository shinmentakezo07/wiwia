//! Port of `wiwi/providers/cline_auto_refresh.py` -- background auto-refresh
//! for Cline OAuth tokens.
//!
//! Cline uses single-use rotating refresh tokens -- every refresh call
//! consumes the old refresh_token and returns a new one. To avoid burning
//! rotations, this refreshes ONLY when the access token is inside the
//! 5-minute lead window before expiry (`REFRESH_LEAD_S`), never on a fixed
//! interval.
//!
//! The sweep runs every `TICK_S` seconds over all configured Cline providers
//! that have stored OAuth state. A per-provider lock prevents concurrent
//! refreshes for the same provider. A circuit breaker backs off
//! exponentially on repeated failures (cap 4h). Unrecoverable errors
//! (`invalid_grant` / `invalid_request`) stop further retries until the user
//! re-connects.
//!
//! The on-demand 401 hook (`refresh_now`) and the background sweeper share
//! the same worker, lock and circuit -- without that, a sweeper tick and a
//! client 401 landing in the same lead window would both present the same
//! single-use refresh token and the loser's `invalid_grant` would mark the
//! provider permanently dead (AUDIT #169).

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde_json::{json, Value};
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tokio::task::JoinHandle;

use wiwi_recovery::CircuitBreaker;

use crate::cline_oauth::{self, RefreshOutcome};

const TICK_S: u64 = 60;
const FIRST_SWEEP_DELAY_S: u64 = 10;
const CIRCUIT_BASE_S: f64 = 5.0 * 60.0;
const CIRCUIT_CAP_S: f64 = 4.0 * 60.0 * 60.0;

fn cline_setting_key(name: &str) -> String {
    format!("cline_oauth:{name}")
}

/// A rotation whose OAuth-record write failed. The replacement single-use
/// grant exists nowhere else -- the upstream already consumed the old one --
/// so it is held here and re-persisted before any later refresh. Without
/// this, the next tick would present the consumed grant, get
/// `invalid_grant`, and retire a provider the operator had to re-login
/// (AUDIT #462).
#[derive(Clone)]
struct Pending {
    record: Value,
    access_token: String,
    owned: Option<String>,
}

/// Everything the worker needs from the app without depending on
/// `wiwi-server` (which would be a crate-graph cycle: this crate is a
/// dependency of `wiwi-core`, which `wiwi-server` depends on). The caller
/// (wired in `main.rs`/`app.rs`) supplies small closures instead.
#[allow(clippy::type_complexity)]
pub struct ClineRefreshDeps {
    /// Read the `cline_oauth:<name>` settings record, if any.
    pub get_setting:
        Arc<dyn Fn(String) -> Pin<Box<dyn Future<Output = Option<Value>> + Send>> + Send + Sync>,
    /// Write the `cline_oauth:<name>` settings record.
    pub set_setting: Arc<
        dyn Fn(String, Value) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>>
            + Send
            + Sync,
    >,
    /// `(provider_name, provider_type)` for every configured provider.
    pub provider_types: Arc<dyn Fn() -> Vec<(String, String)> + Send + Sync>,
    /// Pool-key credentials for a provider, as `(label, credential_value)`.
    pub provider_keys: Arc<dyn Fn(String) -> Vec<(String, String)> + Send + Sync>,
    /// Write a fresh credential value onto the named pool key, in-memory +
    /// DB. Also resets the key's health (mirrors `k.recover(force=True)`).
    pub store_key_credential: Arc<
        dyn Fn(String, String, String) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync,
    >,
}

struct ProviderState {
    lock: AsyncMutex<()>,
    generation: std::sync::atomic::AtomicI64,
}

/// Background task that proactively refreshes Cline tokens before expiry,
/// and serves the gateway's on-demand 401 hook.
pub struct ClineAutoRefresh {
    deps: ClineRefreshDeps,
    states: AsyncMutex<HashMap<String, Arc<ProviderState>>>,
    pending: AsyncMutex<HashMap<String, Pending>>,
    dead_codes: AsyncMutex<HashMap<String, String>>,
    circuit: AsyncMutex<CircuitBreaker>,
    stop: Arc<Notify>,
    stopped: Arc<AtomicBool>,
    task: AsyncMutex<Option<JoinHandle<()>>>,
}

/// Outcome of an operator-triggered rotation (`refresh_key_now`) — the admin
/// refresh endpoint maps `relogin_required` to 401 (a human re-login is
/// needed) and a transient failure to 502.
#[derive(Debug, Clone)]
pub struct RefreshNowOutcome {
    pub ok: bool,
    pub relogin_required: bool,
    pub error: String,
}

impl ClineAutoRefresh {
    pub fn new(deps: ClineRefreshDeps) -> Arc<Self> {
        Arc::new(ClineAutoRefresh {
            deps,
            states: AsyncMutex::new(HashMap::new()),
            pending: AsyncMutex::new(HashMap::new()),
            dead_codes: AsyncMutex::new(HashMap::new()),
            circuit: AsyncMutex::new(CircuitBreaker::new(CIRCUIT_BASE_S, CIRCUIT_CAP_S)),
            stop: Arc::new(Notify::new()),
            stopped: Arc::new(AtomicBool::new(false)),
            task: AsyncMutex::new(None),
        })
    }

    /// Start the background sweep loop. Idempotent.
    pub fn start(self: &Arc<Self>) {
        let mut guard = match self.task.try_lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        if guard.as_ref().is_some_and(|h| !h.is_finished()) {
            return;
        }
        self.stopped.store(false, Ordering::SeqCst);
        let this = self.clone();
        *guard = Some(tokio::spawn(async move {
            this.run().await;
        }));
    }

    /// Stop the background sweep loop and wait for it to finish.
    pub async fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.stop.notify_waiters();
        let handle = self.task.lock().await.take();
        if let Some(h) = handle {
            h.abort();
            let _ = h.await;
        }
    }

    async fn run(&self) {
        tokio::select! {
            _ = tokio::time::sleep(std::time::Duration::from_secs(FIRST_SWEEP_DELAY_S)) => {}
            _ = self.stop.notified() => return,
        }
        while !self.stopped.load(Ordering::SeqCst) {
            if let Err(e) = self.sweep().await {
                tracing::error!(error = %e, "cline_auto_refresh_sweep_error");
            }
            tokio::select! {
                _ = tokio::time::sleep(std::time::Duration::from_secs(TICK_S)) => {}
                _ = self.stop.notified() => return,
            }
        }
    }

    /// Iterate every Cline provider with stored OAuth state. Returns the
    /// number of providers checked.
    async fn sweep(&self) -> Result<usize, String> {
        let mut checked = 0usize;
        for (name, ptype) in (self.deps.provider_types)() {
            if ptype != "cline" {
                continue;
            }
            let record = (self.deps.get_setting)(cline_setting_key(&name)).await;
            let Some(record) = record else { continue };
            let has_refresh = record
                .get("refresh_token")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty());
            if !has_refresh {
                continue;
            }
            checked += 1;
            if let Err(e) = self.check_provider(&name, record).await {
                tracing::error!(provider = %name, error = %e, "cline_auto_refresh_provider_error");
            }
        }
        Ok(checked)
    }

    async fn check_provider(&self, name: &str, record: Value) -> Result<(), String> {
        if self.pending.lock().await.contains_key(name) {
            // A rotation is waiting to be persisted. Flush it before
            // anything else: the *stored* record's refresh_token is the
            // consumed one, so presenting it would kill the provider (#462).
            self.flush_pending(name).await;
            return Ok(());
        }
        let expires_epoch =
            cline_oauth::parse_expires_at(record.get("expires_at").and_then(Value::as_str));
        let due = expires_epoch.is_some_and(|e| cline_oauth::expires_within_lead(e, None));
        if expires_epoch.is_none() || !due {
            return Ok(()); // not due for refresh
        }
        self.refresh_locked(name, true, false).await;
        Ok(())
    }

    /// Retry the record write for a completed rotation, under the lock.
    /// Returns true once the pending rotation is durable.
    pub async fn flush_pending(&self, name: &str) -> bool {
        let state = self.state_for(name).await;
        let _guard = state.lock.lock().await;
        self.persist_pending(name).await.is_some()
    }

    /// Write a pending rotation's record (and pool key) to storage. Caller
    /// must hold the provider's lock. Returns the persisted record, or None
    /// when nothing is pending or the write failed again (the grant stays
    /// in memory for the next attempt rather than being dropped).
    async fn persist_pending(&self, name: &str) -> Option<Value> {
        let pending = self.pending.lock().await.get(name).cloned()?;
        if let Err(e) =
            (self.deps.set_setting)(cline_setting_key(name), pending.record.clone()).await
        {
            tracing::error!(provider = %name, error = %e, "cline_auto_refresh_record_persist_retry_failed");
            return None;
        }
        // Durable now: drop the pending entry before the pool-key write,
        // which a later refresh can redo from the record.
        self.pending.lock().await.remove(name);
        self.store_access_token(name, &pending.access_token, pending.owned.as_deref())
            .await;
        self.bump_generation(name).await;
        self.circuit.lock().await.clear(name);
        tracing::info!(provider = %name, "cline_auto_refresh_pending_persisted");
        Some(pending.record)
    }

    /// On-demand refresh for the gateway's 401 hook. The upstream rejected
    /// the access token, so the stored expiry is irrelevant -- rotate
    /// unconditionally, under the same lock and circuit breaker the sweeper
    /// uses. Returns true when the stored record is fresh afterwards.
    pub async fn refresh_now(&self, name: &str) -> bool {
        self.refresh_locked(name, false, false).await
    }

    /// Manual admin refresh: bypasses the circuit breaker's gate (an
    /// operator explicitly asking for a rotation is the documented way out
    /// of a tripped/dead provider), but still honors the generation check.
    pub async fn refresh_force(&self, name: &str) -> bool {
        self.refresh_locked(name, false, true).await
    }

    /// Port of `refresh_key_now` -- operator-triggered rotation, the admin
    /// refresh endpoint's entry point. The handler must not call
    /// `cline_oauth::refresh_token` itself: a sweeper tick and an operator
    /// clicking "Refresh" inside the same lead window would both present
    /// the same single-use refresh token, and the loser's `invalid_grant`
    /// would mark the provider permanently dead (AUDIT #169).
    ///
    /// `relogin_required` is true only when the grant is permanently
    /// rejected, so the handler can map it to 401 and a transient failure
    /// to 502.
    pub async fn refresh_key_now(&self, name: &str) -> RefreshNowOutcome {
        if self.circuit.lock().await.dead(name) {
            return RefreshNowOutcome {
                ok: false,
                relogin_required: true,
                error: self.dead_message(name).await,
            };
        }
        let record = (self.deps.get_setting)(cline_setting_key(name)).await;
        let has_refresh = record
            .as_ref()
            .and_then(|r| r.get("refresh_token"))
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        if !has_refresh {
            return RefreshNowOutcome {
                ok: false,
                relogin_required: false,
                error: format!("provider '{name}' has no stored Cline tokens; connect first"),
            };
        }
        if self.refresh_locked(name, false, true).await {
            return RefreshNowOutcome {
                ok: true,
                relogin_required: false,
                error: String::new(),
            };
        }
        if self.circuit.lock().await.dead(name) {
            return RefreshNowOutcome {
                ok: false,
                relogin_required: true,
                error: self.dead_message(name).await,
            };
        }
        RefreshNowOutcome {
            ok: false,
            relogin_required: false,
            error: "Cline token refresh failed (transient); retry later".to_string(),
        }
    }

    /// Port of `_dead_message` -- say *why* a re-login is needed.
    async fn dead_message(&self, name: &str) -> String {
        let code = self.dead_code(name).await;
        // Python: `code or 'invalid_grant'` — an empty stored code also falls back.
        let code = code
            .as_deref()
            .filter(|c| !c.is_empty())
            .unwrap_or("invalid_grant");
        format!("Cline refresh token rejected (code: {code}) — re-login required")
    }

    /// Python `cline_auto_refresh._do_refresh`: always record
    /// `resolve_expires_at(result.get("expires_in"))` (formatted `.000Z` and
    /// guarded against an expiry inside the lead window), never the raw
    /// `expires_at` string verbatim.
    fn resolve_record_expires_at(expires_in: Option<i64>) -> String {
        cline_oauth::resolve_expires_at(&expires_in.map(|v| json!(v)).unwrap_or(Value::Null), None)
    }

    async fn refresh_locked(&self, name: &str, require_due: bool, force: bool) -> bool {
        let state = self.state_for(name).await;
        let generation = state.generation.load(Ordering::SeqCst);
        let _guard = state.lock.lock().await;
        // Circuit state is read under the lock so a failure that landed
        // while we waited (a sibling refresh tripping it) is honored.
        if !force && self.circuit.lock().await.blocked(name) {
            return false;
        }
        if state.generation.load(Ordering::SeqCst) != generation {
            // Someone rotated while we waited for the lock: the record is
            // already fresh, and the refresh_token we would present has
            // been consumed by that rotation.
            return true;
        }
        let record = (self.deps.get_setting)(cline_setting_key(name)).await;
        let Some(mut record) = record else {
            return false;
        };
        let has_refresh = record
            .get("refresh_token")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        if !has_refresh {
            return false;
        }
        if self.pending.lock().await.contains_key(name) {
            // A previous rotation never reached the store. Persist it now:
            // the stored record still holds the *consumed* grant, so any
            // refresh attempted against it would be rejected as
            // `invalid_grant` and retire the provider (AUDIT #462).
            let Some(flushed) = self.persist_pending(name).await else {
                return false;
            };
            let expires_epoch =
                cline_oauth::parse_expires_at(flushed.get("expires_at").and_then(Value::as_str));
            if let Some(e) = expires_epoch {
                if !cline_oauth::expires_within_lead(e, None) {
                    return true; // the flushed rotation is fresh; nothing to do
                }
            }
            record = flushed;
        }
        if require_due {
            let expires_epoch =
                cline_oauth::parse_expires_at(record.get("expires_at").and_then(Value::as_str));
            let due = expires_epoch.is_some_and(|e| cline_oauth::expires_within_lead(e, None));
            if expires_epoch.is_none() || !due {
                return false;
            }
        }
        self.do_refresh(name, record).await
    }

    /// Call the refresh endpoint and persist the result. Caller must hold
    /// the provider's lock. Returns true when the tokens were rotated and
    /// stored.
    async fn do_refresh(&self, name: &str, mut record: Value) -> bool {
        let refresh_token_value = record
            .get("refresh_token")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let outcome = cline_oauth::refresh_token(&refresh_token_value).await;
        match outcome {
            RefreshOutcome::Transient => {
                self.circuit.lock().await.trip(name);
                tracing::warn!(provider = %name, "cline_auto_refresh_transient");
                false
            }
            RefreshOutcome::Unrecoverable { code } => {
                // Stop refreshing -- the user must re-login. The code is
                // kept so the admin surface can say *why*.
                self.circuit.lock().await.mark_dead(name);
                self.dead_codes
                    .lock()
                    .await
                    .insert(name.to_string(), code.clone());
                tracing::error!(provider = %name, code = %code, "cline_auto_refresh_unrecoverable");
                false
            }
            RefreshOutcome::Ok {
                access_token,
                refresh_token,
                expires_in,
                ..
            } => {
                // Success -- the grant is consumed and the replacement lives
                // only in memory now, so the two writes below are ordered
                // deliberately:
                //
                // 1. the OAuth record (the new single-use grant) FIRST. It is
                //    the only copy of the replacement; if the pool-key write
                //    then fails we still hold a refreshable provider on the
                //    next run.
                // 2. the pool key(s) second.
                //
                // `owned` is captured BEFORE the mutation: it fingerprints the
                // token this record issued *previously*, which is what tells
                // us which pool keys the rotation is allowed to overwrite.
                let owned = record
                    .get("access_fingerprint")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let obj = record
                    .as_object_mut()
                    .expect("record is an object (refresh_token read succeeded above)");
                obj.insert("refresh_token".to_string(), json!(refresh_token));
                let resolved_expires_at = Self::resolve_record_expires_at(expires_in);
                obj.insert("expires_at".to_string(), json!(resolved_expires_at));
                obj.insert(
                    "access_fingerprint".to_string(),
                    json!(cline_oauth::access_fingerprint(&access_token)),
                );
                // Both writes below must never escape as a panic/exception:
                // the on-demand 401 hook is called from the gateway's request
                // path without a surrounding catch-all, so a propagating
                // error would turn an upstream 401 into a gateway 500
                // instead of surfacing the upstream error. This fn returns
                // bool, not Result, specifically to keep that contract.
                if let Err(e) =
                    (self.deps.set_setting)(cline_setting_key(name), record.clone()).await
                {
                    // AUDIT #462: upstream already consumed the old grant, so this
                    // in-memory copy is the only surviving proof of the login. Leave
                    // pool keys alone (their fingerprints belong to the last durable
                    // record) and flush both on the next tick / 401 hook.
                    tracing::error!(provider = %name, error = %e, "cline_auto_refresh_record_persist_failed");
                    self.pending.lock().await.insert(
                        name.to_string(),
                        Pending {
                            record,
                            access_token,
                            owned,
                        },
                    );
                    return false;
                }
                self.store_access_token(name, &access_token, owned.as_deref())
                    .await;
                self.bump_generation(name).await;
                self.circuit.lock().await.clear(name);
                tracing::info!(provider = %name, "cline_auto_refreshed");
                true
            }
        }
    }

    /// The pool keys this provider's OAuth record is allowed to rotate.
    ///
    /// A Cline provider holds ONE OAuth account but a POOL of keys, and a
    /// rotation invalidates every key caching that account's access token --
    /// but not a key the operator added as a raw API key. Ownership is
    /// tracked by the fingerprint the record stamped on the token it last
    /// issued:
    ///
    /// * a fingerprint present and matching -> exactly those keys;
    /// * no fingerprint yet -> every key (the only reading under which a
    ///   pool whose keys all hold the same account's token stays consistent);
    /// * a fingerprint present but matching nothing -> the first key only
    ///   (the pool has drifted; rotating all would re-clobber protected
    ///   credentials).
    async fn owned_keys(&self, provider: &str, owned: Option<&str>) -> Vec<String> {
        let keys = (self.deps.provider_keys)(provider.to_string());
        if keys.is_empty() {
            return vec![];
        }
        // Python `if not owned:` treats an empty fingerprint as absent.
        let Some(owned) = owned.filter(|o| !o.is_empty()) else {
            return keys.into_iter().map(|(label, _)| label).collect();
        };
        let matches: Vec<String> = keys
            .iter()
            .filter(|(_, cred_value)| cline_oauth::access_fingerprint(cred_value) == owned)
            .map(|(label, _)| label.clone())
            .collect();
        if !matches.is_empty() {
            matches
        } else {
            keys.into_iter().take(1).map(|(label, _)| label).collect()
        }
    }

    /// Write the fresh access token into every pool key this OAuth record
    /// owns. Every rotation path funnels through here -- the background
    /// sweeper, the gateway 401 hook, and the admin connect/refresh
    /// endpoints -- because updating only the first key caused on-demand
    /// 401-refresh retries to pick a still-stale sibling key from the
    /// round-robin cursor, while updating *all* keys destroyed raw
    /// non-OAuth credentials.
    pub async fn store_access_token(
        &self,
        provider: &str,
        access_token_value: &str,
        owned: Option<&str>,
    ) -> usize {
        let targets = self.owned_keys(provider, owned).await;
        for label in &targets {
            (self.deps.store_key_credential)(
                provider.to_string(),
                label.clone(),
                access_token_value.to_string(),
            )
            .await;
        }
        targets.len()
    }

    /// The upstream error code that killed `name`'s circuit, if any.
    pub async fn dead_code(&self, name: &str) -> Option<String> {
        self.dead_codes.lock().await.get(name).cloned()
    }

    /// Drop all per-provider state for `provider`. A refresh that is *in
    /// flight* keeps its entry: popping it mid-refresh would hand the next
    /// caller a brand-new lock and a zeroed generation counter, making it
    /// present an already-consumed grant a second time (AUDIT #169). The
    /// entry is reclaimed on a later, idle call.
    pub async fn forget(&self, provider: &str) {
        let states = self.states.lock().await;
        if let Some(state) = states.get(provider) {
            if state.lock.try_lock().is_err() {
                return; // in flight; leave it alone
            }
        }
        drop(states);
        self.states.lock().await.remove(provider);
        self.dead_codes.lock().await.remove(provider);
        self.pending.lock().await.remove(provider);
        self.circuit.lock().await.clear(provider);
    }

    async fn state_for(&self, name: &str) -> Arc<ProviderState> {
        let mut states = self.states.lock().await;
        states
            .entry(name.to_string())
            .or_insert_with(|| {
                Arc::new(ProviderState {
                    lock: AsyncMutex::new(()),
                    generation: std::sync::atomic::AtomicI64::new(0),
                })
            })
            .clone()
    }

    async fn bump_generation(&self, name: &str) {
        let state = self.state_for(name).await;
        state.generation.fetch_add(1, Ordering::SeqCst);
    }
}

/// Build the async hook the gateway calls when a Cline request 401s.
/// Returns `hook(provider_name, _key_label) -> bool`: true when the
/// provider's access token was rotated and the caller should retry.
#[allow(clippy::type_complexity)]
pub fn refresh_for_provider(
    worker: Arc<ClineAutoRefresh>,
) -> Arc<dyn Fn(String, String) -> Pin<Box<dyn Future<Output = bool> + Send>> + Send + Sync> {
    Arc::new(move |provider_name: String, _key_label: String| {
        let worker = worker.clone();
        Box::pin(async move { worker.refresh_now(&provider_name).await })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    fn make_worker(
        ptypes: Vec<(String, String)>,
        keys: HashMap<String, Vec<(String, String)>>,
        settings: HashMap<String, Value>,
        writes: Arc<StdMutex<Vec<(String, String, String)>>>,
    ) -> Arc<ClineAutoRefresh> {
        let settings_c = Arc::new(settings);
        let settings_get = settings_c.clone();
        let keys_c = Arc::new(keys);
        let keys_get = keys_c.clone();
        let writes_c = writes.clone();
        let deps = ClineRefreshDeps {
            get_setting: Arc::new(move |k| {
                let v = settings_get.get(&k).cloned();
                Box::pin(async move { v })
            }),
            set_setting: Arc::new(|_, _| Box::pin(async { Ok(()) })),
            provider_types: Arc::new(move || ptypes.clone()),
            provider_keys: Arc::new(move |p| keys_get.get(&p).cloned().unwrap_or_default()),
            store_key_credential: Arc::new(move |p, l, s| {
                let w = writes_c.clone();
                Box::pin(async move {
                    w.lock().unwrap().push((p, l, s));
                })
            }),
        };
        ClineAutoRefresh::new(deps)
    }

    fn future_iso() -> String {
        let ts = (wiwi_recovery::wall_clock() + 3600.0) as i64;
        chrono::DateTime::from_timestamp(ts, 0)
            .unwrap()
            .format("%Y-%m-%dT%H:%M:%S.000Z")
            .to_string()
    }

    #[tokio::test]
    async fn sweep_checks_only_cline_with_refresh_token_and_skips_not_due() {
        let mut settings = HashMap::new();
        settings.insert(
            "cline_oauth:p1".into(),
            json!({"refresh_token": "rt1", "expires_at": future_iso()}),
        );
        settings.insert("cline_oauth:p2".into(), json!({"access_token": "a"}));
        settings.insert("cline_oauth:other".into(), json!({"refresh_token": "rt2"}));
        let w = make_worker(
            vec![
                ("p1".into(), "cline".into()),
                ("p2".into(), "cline".into()),
                ("p3".into(), "cline".into()),
                ("other".into(), "openai".into()),
            ],
            HashMap::new(),
            settings,
            Arc::new(StdMutex::new(Vec::new())),
        );
        assert_eq!(w.sweep().await.unwrap(), 1);
    }

    #[tokio::test]
    async fn owned_keys_honors_fingerprints_and_empty_owned() {
        let fp_a = cline_oauth::access_fingerprint("secret-a");
        let mut keys = HashMap::new();
        keys.insert(
            "p".to_string(),
            vec![
                ("k1".into(), "secret-a".into()),
                ("k2".into(), "raw-b".into()),
            ],
        );
        let mut keys2 = HashMap::new();
        keys2.insert(
            "p".to_string(),
            vec![
                ("k1".into(), "secret-a".into()),
                ("k2".into(), "raw-b".into()),
            ],
        );
        let w = make_worker(
            vec![],
            keys,
            HashMap::new(),
            Arc::new(StdMutex::new(Vec::new())),
        );

        assert_eq!(w.owned_keys("p", None).await, vec!["k1", "k2"]);
        assert_eq!(w.owned_keys("p", Some("")).await, vec!["k1", "k2"]);
        assert_eq!(w.owned_keys("p", Some(&fp_a)).await, vec!["k1"]);
        assert_eq!(w.owned_keys("p", Some("unmatched")).await, vec!["k1"]);
        assert!(w.owned_keys("missing", None).await.is_empty());

        let writes = Arc::new(StdMutex::new(Vec::new()));
        let w2 = make_worker(vec![], keys2, HashMap::new(), writes.clone());
        assert_eq!(w2.store_access_token("p", "new-at", Some(&fp_a)).await, 1);
        assert_eq!(
            writes.lock().unwrap().as_slice(),
            &[("p".into(), "k1".into(), "new-at".into())]
        );
    }

    #[tokio::test]
    async fn dead_message_empty_code_falls_back_and_key_now_messages_match() {
        let w = make_worker(
            vec![],
            HashMap::new(),
            HashMap::new(),
            Arc::new(StdMutex::new(Vec::new())),
        );
        assert!(w.dead_code("p").await.is_none());
        assert_eq!(
            w.dead_message("p").await,
            "Cline refresh token rejected (code: invalid_grant) — re-login required"
        );
        w.dead_codes.lock().await.insert("p".into(), String::new());
        assert_eq!(
            w.dead_message("p").await,
            "Cline refresh token rejected (code: invalid_grant) — re-login required"
        );
        w.dead_codes
            .lock()
            .await
            .insert("p".into(), "invalid_request".into());
        assert_eq!(
            w.dead_message("p").await,
            "Cline refresh token rejected (code: invalid_request) — re-login required"
        );

        // Dead circuit short-circuits refresh_key_now before any network call.
        w.circuit.lock().await.mark_dead("p");
        let out = w.refresh_key_now("p").await;
        assert!(!out.ok && out.relogin_required);
        assert_eq!(
            out.error,
            "Cline refresh token rejected (code: invalid_request) — re-login required"
        );

        // forget() on an idle provider clears dead circuit, code and pending.
        w.forget("p").await;
        assert!(!w.circuit.lock().await.dead("p"));
        assert!(w.dead_code("p").await.is_none());

        // Missing record -> exact Python connect-first error.
        let out2 = w.refresh_key_now("p").await;
        assert!(!out2.ok && !out2.relogin_required);
        assert_eq!(
            out2.error,
            "provider 'p' has no stored Cline tokens; connect first"
        );

        // In-flight lock keeps state on forget().
        w.dead_codes
            .lock()
            .await
            .insert("p".into(), "invalid_grant".into());
        let st = w.state_for("p").await;
        let _g = st.lock.lock().await;
        w.forget("p").await;
        drop(_g);
        assert_eq!(w.dead_code("p").await.as_deref(), Some("invalid_grant"));
    }

    #[tokio::test]
    async fn pending_record_db_failure_keeps_grant_and_skips_pool_writes_until_retry() {
        use std::sync::atomic::AtomicBool;
        let fail = Arc::new(AtomicBool::new(true));
        let fail_set = fail.clone();
        let writes: Arc<StdMutex<Vec<(String, String, String)>>> =
            Arc::new(StdMutex::new(Vec::new()));
        let writes_c = writes.clone();
        let deps = ClineRefreshDeps {
            get_setting: Arc::new(|_| Box::pin(async { None })),
            set_setting: Arc::new(move |_, _| {
                let fail = fail_set.clone();
                Box::pin(async move {
                    if fail.load(Ordering::SeqCst) {
                        Err("disk full".to_string())
                    } else {
                        Ok(())
                    }
                })
            }),
            provider_types: Arc::new(Vec::new),
            provider_keys: Arc::new(|_| vec![("k1".into(), "old".into())]),
            store_key_credential: Arc::new(move |p, l, s| {
                let w = writes_c.clone();
                Box::pin(async move {
                    w.lock().unwrap().push((p, l, s));
                })
            }),
        };
        let w = ClineAutoRefresh::new(deps);
        w.pending.lock().await.insert(
            "p1".into(),
            Pending {
                record: json!({"refresh_token": "rt-new"}),
                access_token: "at-new".into(),
                owned: None,
            },
        );
        assert!(!w.flush_pending("p1").await);
        assert!(w.pending.lock().await.contains_key("p1"));
        assert!(writes.lock().unwrap().is_empty());
        assert_eq!(w.state_for("p1").await.generation.load(Ordering::SeqCst), 0);

        fail.store(false, Ordering::SeqCst);
        assert!(w.flush_pending("p1").await);
        assert!(!w.pending.lock().await.contains_key("p1"));
        assert_eq!(
            writes.lock().unwrap().as_slice(),
            &[("p1".to_string(), "k1".to_string(), "at-new".to_string())]
        );
        assert_eq!(w.state_for("p1").await.generation.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn record_expiry_resolves_missing_or_in_lead_forward() {
        for v in [None, Some(10), Some(0)] {
            let s = ClineAutoRefresh::resolve_record_expires_at(v);
            assert!(s.ends_with(".000Z"), "{s}");
            let epoch = cline_oauth::parse_expires_at(Some(&s)).unwrap();
            assert!(epoch - wiwi_recovery::wall_clock() > cline_oauth::REFRESH_LEAD_S as f64);
        }
    }
}
