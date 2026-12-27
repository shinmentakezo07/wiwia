//! Port of `wiwi/server/services/playground.py` — the Playground's hidden
//! virtual key: minting, capping and reuse.

use std::sync::Arc;

use wiwi_auth::{AuthInfo, AuthService, CreateKeyParams, UserInfo};

use crate::app::{key_owner_id, SharedState};

/// TTL keeps an abandoned key from living forever (24 h).
pub const PLAYGROUND_KEY_TTL_S: f64 = 24.0 * 3600.0;
/// Cap of one so repeated use never accumulates live credentials.
pub const MAX_PLAYGROUND_KEYS_PER_USER: usize = 1;

/// Port of `_pg_lock`: per-actor serialization for cold-cache resolution.
/// Weak-valued so an actor id is only retained while a caller holds (or waits
/// on) its lock.
fn pg_lock(state: &SharedState, actor_id: &str) -> Arc<tokio::sync::Mutex<()>> {
    let mut locks = state.pg_locks.lock();
    if let Some(existing) = locks.get(actor_id).and_then(|w| w.upgrade()) {
        return existing;
    }
    locks.retain(|_, w| w.strong_count() > 0);
    let lock = Arc::new(tokio::sync::Mutex::new(()));
    locks.insert(actor_id.to_string(), Arc::downgrade(&lock));
    lock
}

/// Port of `playground_key_usable`: the two credential-liveness conditions.
pub fn playground_key_usable(info: Option<&AuthInfo>) -> bool {
    info.is_some_and(|i| !i.disabled)
}

/// Port of `mint_playground_key`.
pub async fn mint_playground_key(state: &SharedState, actor: &UserInfo) -> Result<String, String> {
    let service = state
        .auth
        .read()
        .await
        .clone()
        .ok_or_else(|| "gateway not initialized".to_string())?;
    let owner_id = key_owner_id(actor);
    let active = service
        .count_keys(owner_id.as_deref(), Some("playground"))
        .await
        .map_err(|e| e.to_string())?;
    if active >= MAX_PLAYGROUND_KEYS_PER_USER as i64 {
        let _ = service
            .expire_keys(
                owner_id.as_deref(),
                Some("playground"),
                MAX_PLAYGROUND_KEYS_PER_USER - 1,
            )
            .await;
    }
    let (plaintext, _kid) = service
        .create_key(CreateKeyParams {
            alias: "playground".to_string(),
            owner_id,
            ttl_seconds: Some(serde_json::json!(PLAYGROUND_KEY_TTL_S)),
            ..Default::default()
        })
        .await
        .map_err(|e| e.to_string())?;
    // Keyed by actor id, not owner id: two actors must never share a cache
    // slot even where they share an owner.
    state.pg_bearers.set(&actor.id, plaintext.clone());
    Ok(plaintext)
}

/// Port of `playground_bearer` — serializes cold-cache re-check + mint per
/// actor under `_pg_lock` so concurrent first-touch requests never mint
/// rival live keys.
pub async fn playground_bearer(state: &SharedState, actor: &UserInfo) -> Result<String, String> {
    let service = state
        .auth
        .read()
        .await
        .clone()
        .ok_or_else(|| "gateway not initialized".to_string())?;
    let lock = pg_lock(state, &actor.id);
    let _guard = lock.lock().await;
    if let Some(plaintext) = state.pg_bearers.get(&actor.id) {
        let info = service.authenticate(&plaintext).await.ok().flatten();
        if playground_key_usable(info.as_ref()) {
            return Ok(plaintext);
        }
    }
    state.pg_bearers.drop_key(&actor.id);
    mint_playground_key(state, actor).await
}

/// Convenience for the admin/session surfaces that need the service type.
pub fn _service_type(_: &AuthService) {}
