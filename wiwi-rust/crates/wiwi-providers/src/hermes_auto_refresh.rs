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
        if guard.is_some() {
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
        let expires_at = cred.get("expires_at").and_then(Value::as_f64);
        if !hermes_oauth::expires_within_lead(
            expires_at,
            wiwi_recovery::wall_clock(),
            hermes_oauth::REFRESH_LEAD_S,
        ) {
            return Ok(()); // not due for refresh
        }
        self.refresh_locked(name, label, true, false).await;
        Ok(())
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
    pub async fn refresh_key_now(
        &self,
        name: &str,
        label: &str,
    ) -> crate::cline_auto_refresh::RefreshNowOutcome {
        use crate::cline_auto_refresh::RefreshNowOutcome;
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
        if require_due {
            let expires_at = cred.get("expires_at").and_then(Value::as_f64);
            if !hermes_oauth::expires_within_lead(
                expires_at,
                wiwi_recovery::wall_clock(),
                hermes_oauth::REFRESH_LEAD_S,
            ) {
                return false;
            }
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
        let Some(access) = result.get("access_token").and_then(Value::as_str) else {
            self.circuit.lock().await.trip(&ident);
            tracing::warn!(provider = %name, key = %label, "hermes_auto_refresh_no_access_token");
            return false;
        };
        let new_refresh = result
            .get("refresh_token")
            .and_then(Value::as_str)
            .or_else(|| cred.get("refresh_token").and_then(Value::as_str));
        let expires_at = hermes_oauth::compute_expires_at(
            result.get("expires_in").unwrap_or(&Value::Null),
            Some(wiwi_recovery::wall_clock()),
        );
        let label_field = cred.get("label").and_then(Value::as_str);
        let new_credential_value =
            hermes_oauth::encode_credential(access, new_refresh, Some(expires_at), label_field);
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
    /// refresh that is *in flight* keeps its entry (AUDIT #169 -- see
    /// `cline_auto_refresh::forget` for the full rationale).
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
