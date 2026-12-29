//! Port of `wiwi/providers/hermes_auto_refresh.py` -- background + on-demand
//! auto-refresh for Hermes (Nous Portal) OAuth accounts.
//!
//! Each Nous Portal account is a separate OAuth identity with its own
//! rotating (single-use) refresh token and its own rate-limit bucket. wiwi
//! stores **one account per provider pool key** as a self-contained
//! `hermes:<json>` credential blob, so the existing key pool + smooth
//! weighted round-robin spreads traffic across accounts and beats any single
//! account's cap (AUDIT #427). This module rotates each account's tokens on
//! its own.
//!
//! Two refreshers cover the two failure windows:
//! * a background sweeper that rotates an account whose access token is
//!   expired, inside the lead window, or of unknown expiry;
//! * an on-demand hook the gateway calls on a 401, rotating unconditionally.
//!
//! Both funnel through one worker so they share one **per-account** lock and
//! one circuit breaker, keyed on `(provider, key_label)` so one account's
//! refresh never serializes or poisons another's (AUDIT #169, #427).
//!
//! An `invalid_grant` / revoked / reused refresh token is terminal for that
//! account (`relogin_required`); only that account's circuit is marked dead,
//! so the rest of the pool keeps serving while the operator reconnects the
//! one dead credential.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Arc;

use serde_json::Value;
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tokio::task::JoinHandle;

use wiwi_recovery::CircuitBreaker;

use crate::hermes_oauth;

const TICK_S: u64 = 60;
const FIRST_SWEEP_DELAY_S: u64 = 10;
const CIRCUIT_BASE_S: f64 = 5.0 * 60.0;
const CIRCUIT_CAP_S: f64 = 4.0 * 60.0 * 60.0;

fn ident_key(provider: &str, label: &str) -> String {
    format!("{provider}\u{1}{label}")
}

/// Outcome of an on-demand refresh request from the admin surface.
#[derive(Debug, Clone)]
pub struct RefreshNowOutcome {
    pub ok: bool,
    pub relogin_required: bool,
    pub error: String,
}

/// Everything the worker needs from the app without depending on
/// `wiwi-server` (crate-graph: this crate feeds `wiwi-core`, which
/// `wiwi-server` depends on -- the reverse edge would cycle).
#[allow(clippy::type_complexity)]
pub struct HermesRefreshDeps {
    /// `(provider_name, provider_type)` for every configured provider.
    pub provider_types: Arc<dyn Fn() -> Vec<(String, String)> + Send + Sync>,
    /// Pool-key credentials for a provider, as `(label, credential_value)`.
    pub provider_keys: Arc<dyn Fn(String) -> Vec<(String, String)> + Send + Sync>,
    /// Write a fresh credential value onto one named pool key, in-memory +
    /// DB. Also resets the key's health (mirrors `k.recover(force=True)`).
    pub update_key_credential: Arc<
        dyn Fn(String, String, String) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync,
    >,
}

struct AccountState {
    lock: AsyncMutex<()>,
    generation: AtomicI64,
}

/// Rotates each Hermes pool key's OAuth token, proactively and on 401.
pub struct HermesAutoRefresh {
    deps: HermesRefreshDeps,
    states: AsyncMutex<HashMap<String, Arc<AccountState>>>,
    circuit: AsyncMutex<CircuitBreaker>,
    stop: Arc<Notify>,
    stopped: Arc<AtomicBool>,
    task: AsyncMutex<Option<JoinHandle<()>>>,
}

impl HermesAutoRefresh {
    pub fn new(deps: HermesRefreshDeps) -> Arc<Self> {
        Arc::new(HermesAutoRefresh {
            deps,
            states: AsyncMutex::new(HashMap::new()),
            circuit: AsyncMutex::new(CircuitBreaker::new(CIRCUIT_BASE_S, CIRCUIT_CAP_S)),
            stop: Arc::new(Notify::new()),
            stopped: Arc::new(AtomicBool::new(false)),
            task: AsyncMutex::new(None),
        })
    }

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
                tracing::error!(error = %e, "hermes_auto_refresh_sweep_error");
            }
            tokio::select! {
                _ = tokio::time::sleep(std::time::Duration::from_secs(TICK_S)) => {}
                _ = self.stop.notified() => return,
            }
        }
    }

    /// Refresh every Hermes pool key whose OAuth token is due. Iterates the
    /// live key pools (one account per key), not a single settings record,
    /// so every connected account is covered.
    async fn sweep(&self) -> Result<usize, String> {
        let mut checked = 0usize;
        for (name, ptype) in (self.deps.provider_types)() {
            if ptype != "hermes" {
                continue;
            }
            for (label, credential_value) in (self.deps.provider_keys)(name.clone()) {
                let Some(cred) = hermes_oauth::decode_credential(&credential_value) else {
                    continue;
                };
                let has_refresh = cred
                    .get("refresh_token")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty());
                if !has_refresh {
                    continue; // bare token or raw key: nothing to rotate
                }
                checked += 1;
                if let Err(e) = self.check_account(&name, &label, &cred).await {
                    tracing::error!(provider = %name, key = %label, error = %e, "hermes_auto_refresh_account_error");
                }
            }
        }
        Ok(checked)
    }

    async fn check_account(
        &self,
        name: &str,
        label: &str,
        cred: &serde_json::Map<String, Value>,
    ) -> Result<(), String> {
        if !Self::is_due(cred) {
            return Ok(()); // not due for refresh
        }
        self.refresh_locked(name, label, true, false).await;
        Ok(())
    }

    /// Python `hermes_oauth.expires_within_lead(cred.get("expires_at"), time.time())`:
    /// `float(expires_at)` also accepts numeric strings, and unknown/unparseable
    /// expiry counts as due.
    fn expires_at_value(cred: &serde_json::Map<String, Value>) -> Option<f64> {
        cred.get("expires_at").and_then(|v| {
            v.as_f64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
        })
    }

    fn is_due(cred: &serde_json::Map<String, Value>) -> bool {
        hermes_oauth::expires_within_lead(
            Self::expires_at_value(cred),
            wiwi_recovery::wall_clock(),
            hermes_oauth::REFRESH_LEAD_S,
        )
    }

    /// Pure credential-build step of `_do_refresh` after a successful token
    /// exchange: Python treats an empty `access_token` as missing (`if not access`),
    /// and falls back to the old `refresh_token` when the new one is empty
    /// (`result.get("refresh_token") or cred.get("refresh_token")`).
    fn build_rotated_credential(
        cred: &serde_json::Map<String, Value>,
        result: &serde_json::Map<String, Value>,
    ) -> Option<String> {
        let access = result
            .get("access_token")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())?;
        let new_refresh = result
            .get("refresh_token")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| cred.get("refresh_token").and_then(Value::as_str));
        let expires_at = hermes_oauth::compute_expires_at(
            result.get("expires_in").unwrap_or(&Value::Null),
            Some(wiwi_recovery::wall_clock()),
        );
        let label_field = cred.get("label").and_then(Value::as_str);
        Some(hermes_oauth::encode_credential(
            access,
            new_refresh,
            Some(expires_at),
            label_field,
        ))
    }

    /// On-demand refresh for the gateway's 401 hook, for one account.
    pub async fn refresh_now(&self, name: &str, label: &str) -> bool {
        self.refresh_locked(name, label, false, false).await
    }

    /// Manual admin refresh: bypasses the circuit breaker's gate.
    pub async fn refresh_force(&self, name: &str, label: &str) -> bool {
        self.refresh_locked(name, label, false, true).await
    }

    /// Port of `refresh_key_now` -- the admin refresh endpoint's entry
    /// point. The handler must not call `refresh_access_token` itself: a
    /// sweeper tick and an operator clicking "Refresh" inside the same
    /// lead window would both present the same single-use refresh token,
    /// and the loser's `invalid_grant` would retire the account (AUDIT
    /// #169, #427). A dead circuit means the account's grant was
    /// permanently rejected, so the handler can map it to 401; anything
    /// else is transient and maps to 502.
    pub async fn refresh_key_now(&self, name: &str, label: &str) -> RefreshNowOutcome {
        if self.refresh_locked(name, label, false, true).await {
            return RefreshNowOutcome {
                ok: true,
                relogin_required: false,
                error: String::new(),
            };
        }
        let relogin = self.circuit.lock().await.dead(&ident_key(name, label));
        RefreshNowOutcome {
            ok: false,
            relogin_required: relogin,
            error: if relogin {
                "refresh token rejected; a fresh device-code login is required".to_string()
            } else {
                "refresh failed; the account's circuit may be tripped".to_string()
            },
        }
    }

    async fn refresh_locked(
        &self,
        name: &str,
        label: &str,
        require_due: bool,
        force: bool,
    ) -> bool {
        let ident = ident_key(name, label);
        let state = self.state_for(&ident).await;
        let generation = state.generation.load(Ordering::SeqCst);
        let _guard = state.lock.lock().await;
        // Circuit state is read under the lock so a failure that landed
        // while we waited (a sibling refresh tripping it) is honored.
        if !force && self.circuit.lock().await.blocked(&ident) {
            return false;
        }
        if state.generation.load(Ordering::SeqCst) != generation {
            // Someone rotated while we waited: the account is already
            // fresh, and the refresh_token we would present has been
            // consumed by that rotation.
            return true;
        }
        let Some(cred) = self.live_credential(name, label).await else {
            return false;
        };
        let has_refresh = cred
            .get("refresh_token")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        if !has_refresh {
            return false;
        }
        if require_due && !Self::is_due(&cred) {
            return false;
        }
        self.do_refresh(name, label, &cred).await
    }

    /// The current credential blob for one pool key, read from the live
    /// router rather than a cached record, so a rotation by another caller
    /// (or a manual admin refresh) is seen immediately.
    async fn live_credential(
        &self,
        provider: &str,
        label: &str,
    ) -> Option<serde_json::Map<String, Value>> {
        let keys = (self.deps.provider_keys)(provider.to_string());
        let (_, credential_value) = keys.into_iter().find(|(l, _)| l == label)?;
        hermes_oauth::decode_credential(&credential_value)
    }

    /// Exchange one account's refresh token and persist the result. Caller
    /// must hold the account's lock.
    async fn do_refresh(
        &self,
        name: &str,
        label: &str,
        cred: &serde_json::Map<String, Value>,
    ) -> bool {
        let ident = ident_key(name, label);
        let refresh_token_value = cred
            .get("refresh_token")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let result = hermes_oauth::refresh_access_token(&refresh_token_value, None).await;
        let result = match result {
            Ok(r) => r,
            Err(e) => {
                if e.relogin_required {
                    // This account's refresh grant is dead (revoked / reused
                    // / invalid_grant): stop retrying THIS account until a
                    // human re-authenticates it. The circuit is per-account,
                    // so sibling accounts keep serving (AUDIT #427).
                    self.circuit.lock().await.mark_dead(&ident);
                    tracing::error!(provider = %name, key = %label, code = ?e.code, "hermes_auto_refresh_unrecoverable");
                } else {
                    self.circuit.lock().await.trip(&ident);
                    tracing::warn!(provider = %name, key = %label, code = ?e.code, "hermes_auto_refresh_transient");
                }
                return false;
            }
        };
        let Some(new_credential_value) = Self::build_rotated_credential(cred, &result) else {
            self.circuit.lock().await.trip(&ident);
            tracing::warn!(provider = %name, key = %label, "hermes_auto_refresh_no_access_token");
            return false;
        };
        // Persist the new credential to the pool key BEFORE anything that
        // can fail for a YAML-defined provider, so a crash leaves the fresh
        // token on the key rather than the reverse.
        self.update_key_credential(name, label, &new_credential_value)
            .await;
        state_bump(&self.states, &ident).await;
        self.circuit.lock().await.clear(&ident);
        tracing::info!(provider = %name, key = %label, "hermes_auto_refreshed");
        true
    }

    /// Rotate ONE pool key's credential in memory + DB. Only the named
    /// account's key is touched -- a rotation must never clobber a sibling
    /// account's credential (AUDIT #427).
    async fn update_key_credential(&self, provider: &str, label: &str, new_credential_value: &str) {
        (self.deps.update_key_credential)(
            provider.to_string(),
            label.to_string(),
            new_credential_value.to_string(),
        )
        .await;
    }

    /// Drop all per-account state for one `(provider, key_label)`. A
    /// refresh that is *in flight* keeps its entry (AUDIT #169).
    pub async fn forget(&self, provider: &str, label: &str) {
        let ident = ident_key(provider, label);
        let states = self.states.lock().await;
        if let Some(state) = states.get(&ident) {
            if state.lock.try_lock().is_err() {
                return; // in flight; leave it alone
            }
        }
        drop(states);
        self.states.lock().await.remove(&ident);
        self.circuit.lock().await.clear(&ident);
    }

    async fn state_for(&self, ident: &str) -> Arc<AccountState> {
        let mut states = self.states.lock().await;
        states
            .entry(ident.to_string())
            .or_insert_with(|| {
                Arc::new(AccountState {
                    lock: AsyncMutex::new(()),
                    generation: AtomicI64::new(0),
                })
            })
            .clone()
    }
}

async fn state_bump(states: &AsyncMutex<HashMap<String, Arc<AccountState>>>, ident: &str) {
    let mut guard = states.lock().await;
    let state = guard.entry(ident.to_string()).or_insert_with(|| {
        Arc::new(AccountState {
            lock: AsyncMutex::new(()),
            generation: AtomicI64::new(0),
        })
    });
    state.generation.fetch_add(1, Ordering::SeqCst);
}

/// Build the async hook the gateway calls when a Hermes request 401s.
/// Returns `hook(provider_name, key_label) -> bool`: true when that
/// account's access token was rotated and the caller should retry.
#[allow(clippy::type_complexity)]
pub fn refresh_for_provider(
    worker: Arc<HermesAutoRefresh>,
) -> Arc<dyn Fn(String, String) -> Pin<Box<dyn Future<Output = bool> + Send>> + Send + Sync> {
    Arc::new(move |provider_name: String, key_label: String| {
        let worker = worker.clone();
        Box::pin(async move { worker.refresh_now(&provider_name, &key_label).await })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn make_worker(
        ptypes: Vec<(String, String)>,
        keys: HashMap<String, Vec<(String, String)>>,
    ) -> Arc<HermesAutoRefresh> {
        let keys_c = Arc::new(keys);
        HermesAutoRefresh::new(HermesRefreshDeps {
            provider_types: Arc::new(move || ptypes.clone()),
            provider_keys: Arc::new(move |p| keys_c.get(&p).cloned().unwrap_or_default()),
            update_key_credential: Arc::new(|_, _, _| Box::pin(async {})),
        })
    }

    #[tokio::test]
    async fn sweep_selects_only_hermes_oauth_keys_with_refresh_and_skips_not_due() {
        let future = wiwi_recovery::wall_clock() + 3600.0;
        let good = hermes_oauth::encode_credential("at", Some("rt"), Some(future), Some("acct"));
        let no_rt = hermes_oauth::encode_credential("at2", None, Some(future), None);
        let mut keys = HashMap::new();
        keys.insert(
            "h".to_string(),
            vec![
                ("raw".into(), "sk-raw".into()),
                ("bare".into(), "hermes:just-token".into()),
                ("nort".into(), no_rt),
                ("acct".into(), good),
            ],
        );
        let w = make_worker(
            vec![
                ("h".into(), "hermes".into()),
                ("x".into(), "opencode".into()),
            ],
            keys,
        );
        // Only `acct` is a managed account, and its far-future expiry means no network call.
        assert_eq!(w.sweep().await.unwrap(), 1);
    }

    #[test]
    fn rotated_credential_rules_match_python() {
        let cred = match serde_json::from_str::<Value>(
            r#"{"access_token":"old","refresh_token":"old-rt","label":"acct"}"#,
        ) {
            Ok(Value::Object(m)) => m,
            _ => unreachable!(),
        };
        // Empty access token is falsy in Python (`if not access`) -> None (trip).
        let r_empty = json!({"access_token": "", "refresh_token": "new-rt"});
        assert!(
            HermesAutoRefresh::build_rotated_credential(&cred, r_empty.as_object().unwrap())
                .is_none()
        );

        // Empty new refresh_token falls back to old (`or cred.get("refresh_token")`).
        let r_rot = json!({"access_token": "new-at", "refresh_token": "", "expires_in": 3600});
        let enc =
            HermesAutoRefresh::build_rotated_credential(&cred, r_rot.as_object().unwrap()).unwrap();
        let back = hermes_oauth::decode_credential(&enc).unwrap();
        assert_eq!(back["access_token"], json!("new-at"));
        assert_eq!(back["refresh_token"], json!("old-rt"));
        assert_eq!(back["label"], json!("acct"));
        assert!(
            HermesAutoRefresh::expires_at_value(&back).unwrap() - wiwi_recovery::wall_clock()
                > 3000.0
        );

        // Missing expires_in resolves to 2*lead ahead -> NOT due on next sweep (#425).
        let r_noexp = json!({"access_token": "new-at"});
        let enc2 = HermesAutoRefresh::build_rotated_credential(&cred, r_noexp.as_object().unwrap())
            .unwrap();
        let back2 = hermes_oauth::decode_credential(&enc2).unwrap();
        assert!(!HermesAutoRefresh::is_due(&back2));
    }

    #[test]
    fn expiry_lead_accepts_numeric_strings_and_unknown_is_due() {
        let mut m = serde_json::Map::new();
        m.insert("expires_at".into(), json!("99999999999"));
        assert!(!HermesAutoRefresh::is_due(&m));
        m.insert("expires_at".into(), json!("not-a-date"));
        assert!(HermesAutoRefresh::is_due(&m));
        let empty = serde_json::Map::new();
        assert!(HermesAutoRefresh::is_due(&empty));
    }

    #[tokio::test]
    async fn refresh_key_now_dead_circuit_and_forget_match_python() {
        let w = make_worker(vec![], HashMap::new());
        let ident = ident_key("h", "l");
        w.circuit.lock().await.mark_dead(&ident);
        let out = w.refresh_key_now("h", "l").await;
        assert!(!out.ok && out.relogin_required);
        assert_eq!(
            out.error,
            "refresh token rejected; a fresh device-code login is required"
        );

        // Force refresh bypasses a merely tripped circuit, but without a live
        // credential returns false and reports non-relogin failure.
        let out2 = w.refresh_key_now("other", "l").await;
        assert!(!out2.ok && !out2.relogin_required);
        assert_eq!(
            out2.error,
            "refresh failed; the account's circuit may be tripped"
        );

        // forget() on an idle account clears the dead circuit.
        w.forget("h", "l").await;
        assert!(!w.circuit.lock().await.dead(&ident));

        // In-flight account keeps state on forget().
        w.circuit.lock().await.mark_dead(&ident);
        let st = w.state_for(&ident).await;
        let _g = st.lock.lock().await;
        w.forget("h", "l").await;
        drop(_g);
        assert!(w.circuit.lock().await.dead(&ident));
    }
}
