//! Port of `wiwi/server/services/playground.py` — the Playground's hidden
//! virtual key: minting, capping and reuse.

use wiwi_auth::{AuthInfo, AuthService, CreateKeyParams, UserInfo};

use crate::app::{key_owner_id, SharedState};

/// TTL keeps an abandoned key from living forever (24 h).
pub const PLAYGROUND_KEY_TTL_S: f64 = 24.0 * 3600.0;
/// Cap of one so repeated use never accumulates live credentials.
pub const MAX_PLAYGROUND_KEYS_PER_USER: usize = 1;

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
            .expire_keys(owner_id.as_deref(), Some("playground"), 0)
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
    state
        .pg_bearers
        .write()
        .await
        .insert(actor.id.clone(), plaintext.clone());
    Ok(plaintext)
}

/// Port of `playground_bearer`.
pub async fn playground_bearer(state: &SharedState, actor: &UserInfo) -> Result<String, String> {
    let service = state
        .auth
        .read()
        .await
        .clone()
        .ok_or_else(|| "gateway not initialized".to_string())?;
    let cached = state.pg_bearers.read().await.get(&actor.id).cloned();
    if let Some(plaintext) = cached {
        let info = service.authenticate(&plaintext).await.ok().flatten();
        if playground_key_usable(info.as_ref()) {
            return Ok(plaintext);
        }
    }
    state.pg_bearers.write().await.remove(&actor.id);
    mint_playground_key(state, actor).await
}

/// Convenience for the admin/session surfaces that need the service type.
pub fn _service_type(_: &AuthService) {}
