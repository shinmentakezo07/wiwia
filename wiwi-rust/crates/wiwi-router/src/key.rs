//! Port of the key-pool half of `wiwi/router/router.py`:
//! `ProviderKey` (lifecycle state machine) and `ProviderAccount` (smooth WRR,
//! sequential mode, health accounting).

use parking_lot::Mutex;
use std::collections::HashSet;
use std::sync::Arc;

use crate::clock::{monotonic, sleep_ms};
use crate::retries::deployment_scoped_failure;
use serde_json::json;

/// Port of `KEY_STATUSES`.
pub const KEY_STATUSES: &[&str] = &["active", "cooling", "invalid", "disabled", "probation"];

/// Port of `ProviderKey`.
#[derive(Debug, Clone)]
pub struct ProviderKey {
    pub label: String,
    pub secret: String,
    pub weight: i64,
    pub enabled: bool,
    /// active | cooling | invalid | disabled | probation
    pub status: String,
    pub cooldown_until: f64,
    pub last_used: f64,
    /// smooth WRR state
    pub current_weight: f64,
    pub req_count: i64,
    pub err_count: i64,
}

impl ProviderKey {
    pub fn new(
        label: impl Into<String>,
        secret: impl Into<String>,
        weight: i64,
        enabled: bool,
    ) -> Self {
        ProviderKey {
            label: label.into(),
            secret: secret.into(),
            weight,
            enabled,
            status: "active".to_string(),
            cooldown_until: 0.0,
            last_used: 0.0,
            current_weight: 0.0,
            req_count: 0,
            err_count: 0,
        }
    }

    /// Port of the `available` property.
    ///
    /// A credential-less key cannot build an outbound request at all:
    /// `Authorization: Bearer ` is rejected before connect, which surfaced as a
    /// generic 502. Empty-secret rows are placeholders a no-secrets backup
    /// import deliberately creates; they must stay out of rotation until an
    /// operator supplies the secret.
    pub fn available(&self) -> bool {
        self.available_at(monotonic())
    }

    /// `available` as of the monotonic time *now*.
    ///
    /// Split out so the retry loop can ask whether a cooling key has revived
    /// by the time a backoff would end (AUDIT #628) instead of sleeping and
    /// then finding nothing to pick.
    pub fn available_at(&self, now: f64) -> bool {
        if self.secret.trim().is_empty() {
            return false;
        }
        if !self.enabled
            || !matches!(
                self.status.as_str(),
                "active" | "cooling" | "invalid" | "probation"
            )
        {
            return false;
        }
        if self.status == "cooling" || self.status == "invalid" {
            // A timed cooldown revives itself once the window elapses. A
            // terminal `invalid` has `cooldown_until == 0.0` and stays out of
            // rotation until the healer or an admin resets it (AUDIT #115).
            return self.cooldown_until > 0.0 && now >= self.cooldown_until;
        }
        true
    }

    /// Port of `mark_cooling`.
    pub fn mark_cooling(&mut self, seconds: f64) {
        self.status = "cooling".to_string();
        self.cooldown_until = monotonic() + seconds;
    }

    /// Port of `mark_invalid`.
    ///
    /// `invalid` used to be terminal: `recover()` only revived `cooling` keys,
    /// so a transient provider-side 5xx storm permanently removed a key from
    /// rotation with no recovery path (AUDIT #69). The retirement is now a
    /// timed cooldown — when *seconds* is given the key revives itself once the
    /// window elapses, exactly like a cooling key. Passing `None` keeps the
    /// historical terminal behaviour for genuinely dead credentials.
    pub fn mark_invalid(&mut self, seconds: Option<f64>) {
        self.status = "invalid".to_string();
        match seconds {
            Some(s) if s > 0.0 => self.cooldown_until = monotonic() + s,
            _ => self.cooldown_until = 0.0,
        }
    }

    /// Port of `recover`.
    ///
    /// A terminal `invalid` (`cooldown_until == 0.0`) is deliberately NOT
    /// revived here. `force` is the admin reset: it skips the cooldown gate and
    /// always clears the failure streak and WRR deficit (AUDIT #199).
    pub fn recover(&mut self, force: bool) {
        if force {
            self.status = "active".to_string();
            self.cooldown_until = 0.0;
            self.err_count = 0;
            self.current_weight = 0.0;
            return;
        }
        let expired = monotonic() >= self.cooldown_until;
        let timed =
            self.status == "cooling" || (self.status == "invalid" && self.cooldown_until > 0.0);
        if !(timed && expired) {
            return;
        }
        self.status = "active".to_string();
        if self.err_count != 0 {
            self.err_count = 0;
        }
        self.current_weight = 0.0;
    }

    /// Port of `mark_recovered` — healer restore: probation with a fresh slate.
    pub fn mark_recovered(&mut self) {
        self.status = "probation".to_string();
        self.cooldown_until = 0.0;
        self.err_count = 0;
        self.current_weight = 0.0;
    }

    /// Port of `explain`.
    pub fn explain(&self) -> String {
        if !self.enabled {
            return format!("{}: disabled (switch off, not a failure)", self.label);
        }
        if self.status == "cooling" {
            return format!(
                "{}: cooling for {:.0}s more",
                self.label,
                self.cooldown_until - monotonic()
            );
        }
        if self.status == "invalid" {
            if self.cooldown_until > 0.0 {
                return format!(
                    "{}: retired, revives in {:.0}s",
                    self.label,
                    self.cooldown_until - monotonic()
                );
            }
            return format!(
                "{}: retired until an operator or the healer resets it",
                self.label
            );
        }
        if self.status == "probation" {
            return format!(
                "{}: probation (reduced weight until it graduates)",
                self.label
            );
        }
        format!("{}: active", self.label)
    }
}

/// Port of `FailoverMode` at the pool boundary (`"standard"` | `"any_error"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailoverMode {
    Standard,
    AnyError,
}

impl FailoverMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            FailoverMode::Standard => "standard",
            FailoverMode::AnyError => "any_error",
        }
    }
}

/// A key snapshot handed to a caller; the live row stays owned by the account.
#[derive(Debug, Clone)]
pub struct PickedKey {
    pub label: String,
    pub secret: String,
}

#[derive(Debug, Default)]
struct KeyPool {
    keys: Vec<ProviderKey>,
    /// sequential key cursor (when `round_robin == false`)
    seq_idx: usize,
}

/// Port of `ProviderAccount`.
#[derive(Debug)]
pub struct ProviderAccount {
    pub name: String,
    pub provider_type: String,
    pub base_url: String,
    pub timeout_s: f64,
    pub extra_headers: std::collections::HashMap<String, String>,
    pub round_robin: bool,
    /// Account-level switch: `false` removes the whole provider from rotation.
    pub enabled: bool,
    /// Optional caller-facing alias id, mirrored from `ProviderDef.alias_id`.
    pub alias_id: Mutex<Option<String>>,
    pool: Arc<Mutex<KeyPool>>,
}

impl ProviderAccount {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        name: impl Into<String>,
        provider_type: impl Into<String>,
        base_url: impl Into<String>,
        timeout_s: f64,
        extra_headers: std::collections::HashMap<String, String>,
        round_robin: bool,
        enabled: bool,
        keys: Vec<ProviderKey>,
        alias_id: Option<String>,
    ) -> Self {
        ProviderAccount {
            name: name.into(),
            provider_type: provider_type.into(),
            base_url: base_url.into(),
            timeout_s,
            extra_headers,
            round_robin,
            enabled,
            alias_id: Mutex::new(alias_id),
            pool: Arc::new(Mutex::new(KeyPool { keys, seq_idx: 0 })),
        }
    }

    /// Clone this account under a new name, sharing the live key pool so key
    /// health, cooldowns, and rotation cursors survive the rename.
    pub fn clone_renamed(&self, new_name: &str) -> Self {
        ProviderAccount {
            name: new_name.to_string(),
            provider_type: self.provider_type.clone(),
            base_url: self.base_url.clone(),
            timeout_s: self.timeout_s,
            extra_headers: self.extra_headers.clone(),
            round_robin: self.round_robin,
            enabled: self.enabled,
            alias_id: Mutex::new(self.alias_id.lock().clone()),
            pool: self.pool.clone(),
        }
    }

    /// Port of the `healthy` property: an account-level disable is a hard stop.
    pub fn healthy(&self) -> bool {
        self.healthy_at(monotonic())
    }

    /// `healthy` as of the monotonic time *now* (AUDIT #628).
    pub fn healthy_at(&self, now: f64) -> bool {
        if !self.enabled {
            return false;
        }
        self.pool.lock().keys.iter().any(|k| k.available_at(now))
    }

    /// Port of `_has_live_sibling` — true when a key other than *key* could
    /// take the next pick. Keys are cloned snapshots in Rust, so identity is
    /// the label.
    pub fn has_live_sibling(&self, key: &ProviderKey) -> bool {
        self.pool
            .lock()
            .keys
            .iter()
            .any(|k| k.label != key.label && k.available())
    }

    /// Port of `get_key` — resolve the live pool entry (by label).
    pub fn get_key(&self, label: &str) -> Option<ProviderKey> {
        self.pool
            .lock()
            .keys
            .iter()
            .find(|k| k.label == label)
            .cloned()
    }

    /// All keys, snapshotted for admin output.
    pub fn keys(&self) -> Vec<ProviderKey> {
        self.pool.lock().keys.clone()
    }

    /// Replace the pool (admin edits).
    pub fn set_keys(&self, keys: Vec<ProviderKey>) {
        let mut pool = self.pool.lock();
        pool.keys = keys;
        pool.seq_idx = 0;
    }

    /// Mutate one live key in place; returns false when the label is unknown.
    pub fn update_key(&self, label: &str, f: impl FnOnce(&mut ProviderKey)) -> bool {
        let mut pool = self.pool.lock();
        match pool.keys.iter_mut().find(|k| k.label == label) {
            Some(k) => {
                f(k);
                true
            }
            None => false,
        }
    }

    /// Port of `pick_key`.
    ///
    /// When `round_robin` is true (default): smooth weighted round-robin over
    /// available keys (nginx algorithm). When false: sequential selection — the
    /// first available key in list order, advancing the cursor only when the
    /// current key is unavailable. `exclude_labels` lets cycle / any-error
    /// failover skip a specific key. `probation_weight` scales the effective
    /// weight of a probation key. Returns `(key, retry_in)` where `retry_in` is
    /// only meaningful when the key is `None`.
    pub fn pick_key(
        &self,
        exclude_labels: &HashSet<String>,
        probation_weight: f64,
    ) -> (Option<PickedKey>, f64) {
        if !self.enabled {
            return (None, 0.0);
        }
        let mut pool = self.pool.lock();
        for k in pool.keys.iter_mut() {
            k.recover(false);
        }
        let now = monotonic();
        let mut avail: Vec<usize> = (0..pool.keys.len())
            .filter(|&i| {
                let k = &pool.keys[i];
                k.available() && !exclude_labels.contains(&k.label)
            })
            .collect();
        if avail.is_empty() {
            // fall back to the full available list if every key is excluded
            avail = (0..pool.keys.len())
                .filter(|&i| pool.keys[i].available())
                .collect();
            if avail.is_empty() {
                let soonest = pool
                    .keys
                    .iter()
                    .filter(|k| {
                        (k.status == "cooling" || k.status == "invalid") && k.cooldown_until > now
                    })
                    .map(|k| k.cooldown_until)
                    .fold(None::<f64>, |acc, c| Some(acc.map_or(c, |a| a.min(c))));
                return (
                    None,
                    match soonest {
                        Some(s) => s - now,
                        None => 5.0,
                    },
                );
            }
        }

        if !self.round_robin {
            // Sequential: find the first available key at/after the cursor.
            let n = pool.keys.len();
            let start = pool.seq_idx;
            let mut chosen_idx = None;
            for offset in 0..n {
                let idx = (start + offset) % n;
                let k = &pool.keys[idx];
                if k.available() && !exclude_labels.contains(&k.label) {
                    chosen_idx = Some(idx);
                    break;
                }
            }
            if let Some(idx) = chosen_idx {
                pool.seq_idx = idx;
                let key = PickedKey {
                    label: pool.keys[idx].label.clone(),
                    secret: pool.keys[idx].secret.clone(),
                };
                pool.keys[idx].last_used = monotonic();
                return (Some(key), 0.0);
            }
            // Fallback (should not reach here since avail is non-empty)
            let k = &mut pool.keys[avail[0]];
            let key = PickedKey {
                label: k.label.clone(),
                secret: k.secret.clone(),
            };
            k.last_used = monotonic();
            return (Some(key), 0.0);
        }

        // Smooth WRR (nginx algorithm) over the (possibly excluded) avail list.
        let weights: Vec<f64> = avail
            .iter()
            .map(|&i| {
                let k = &pool.keys[i];
                k.weight as f64
                    * if k.status == "probation" {
                        probation_weight
                    } else {
                        1.0
                    }
            })
            .collect();
        let total: f64 = weights.iter().sum();
        for (&i, w) in avail.iter().zip(weights.iter()) {
            pool.keys[i].current_weight += w;
        }
        let mut best = avail[0];
        for &i in &avail {
            if pool.keys[i].current_weight > pool.keys[best].current_weight {
                best = i;
            }
        }
        pool.keys[best].current_weight -= total;
        let key = PickedKey {
            label: pool.keys[best].label.clone(),
            secret: pool.keys[best].secret.clone(),
        };
        pool.keys[best].last_used = monotonic();
        (Some(key), 0.0)
    }

    /// Port of `on_result`.
    ///
    /// Updates a key's health counters after a request completes.
    /// `failover_mode` is either the historical `standard` behaviour
    /// (429 -> cooldown, 5xx left to `Deployment::record_fail`, 401/403 ->
    /// invalid) or `any_error` (every non-200 applies a short cooling window;
    /// auth errors count as 2 consecutive failures).
    pub fn on_result(
        &self,
        label: Option<&str>,
        status: Option<u16>,
        retry_after: Option<f64>,
        failover_mode: FailoverMode,
        key_max_consecutive_fails: i64,
    ) {
        let (Some(label), Some(status)) = (label, status) else {
            return;
        };
        let mut pool = self.pool.lock();
        // Computed before the mutable borrow below: whether cooling this key
        // would actually move the next pick somewhere else (AUDIT #627).
        let live_sibling = pool.keys.iter().any(|k| k.label != label && k.available());
        let Some(key) = pool.keys.iter_mut().find(|k| k.label == label) else {
            return;
        };
        if status == 200 {
            key.req_count += 1;
            key.err_count = 0;
            if key.status == "probation" {
                key.status = "active".to_string();
                tracing::info!(
                    kind = "key",
                    provider = %self.name,
                    key = %key.label,
                    "healer_probation_graduated"
                );
            }
            return;
        }
        if status == 429 && !retry_after.map(|r| r > 0.0).unwrap_or(false) {
            // A 429 that states no Retry-After is an availability signal about
            // the DEPLOYMENT, not a quota statement about the credential: the
            // caller charges it to the deployment and the key stays in rotation
            // (AUDIT #469).
            return;
        }
        if failover_mode == FailoverMode::AnyError {
            // The cooling window exists to move the next pick to another key.
            // When this is the pool's only live key there is nothing to move
            // to, and cooling it merely removes the credential: the request
            // loses its retry and every deployment sharing the key answers
            // 503 for the window. A deployment fault is what `standard`
            // charges to `Deployment::record_fail` instead, so the key is
            // left alone. A credential or quota signal is different: it says
            // every model on this key would fail the same way (AUDIT #627).
            if deployment_scoped_failure(Some(status), retry_after) && !live_sibling {
                return;
            }
            key.err_count += if status == 401 || status == 403 { 2 } else { 1 };
            if key.err_count >= key_max_consecutive_fails {
                // Retire for a bounded window rather than forever (AUDIT #69).
                // Auth errors keep a longer window because a bad credential is
                // less likely to self-heal, but still recover.
                let window: f64 = 60.0
                    * if status == 401 || status == 403 {
                        2.0
                    } else {
                        1.0
                    };
                key.mark_invalid(Some(window.min(600.0)));
            } else {
                // short cooldown so the next request rotates to a different key
                let ra = retry_after.filter(|ra| *ra > 0.0).unwrap_or(5.0);
                key.mark_cooling(ra.min(30.0));
            }
            return;
        }
        // standard mode
        if status == 429 {
            key.err_count += 1;
            key.mark_cooling(retry_after.filter(|r| *r > 0.0).unwrap_or(30.0));
        } else if status == 401 || status == 403 {
            key.err_count += 1;
            key.mark_invalid(Some(600.0));
        }
    }

    /// Port of `on_result_locked` — the serialized variant. A `std::sync`
    /// mutex already serializes the mutation, so this is the same call.
    pub fn on_result_locked(
        &self,
        label: Option<&str>,
        status: Option<u16>,
        retry_after: Option<f64>,
        failover_mode: FailoverMode,
        key_max_consecutive_fails: i64,
    ) {
        self.on_result(
            label,
            status,
            retry_after,
            failover_mode,
            key_max_consecutive_fails,
        );
    }

    /// Admin reset: force every key back to active, or one by label.
    pub fn reset_key(&self, label: &str) -> bool {
        self.update_key(label, |k| k.recover(true))
    }

    /// JSON view used by the admin API, mirroring the Python field names.
    pub fn to_json(&self) -> serde_json::Value {
        let alias = self.alias_id.lock().clone();
        let keys: Vec<serde_json::Value> = self
            .keys()
            .iter()
            .map(|k| {
                json!({
                    "label": k.label,
                    "weight": k.weight,
                    "enabled": k.enabled,
                    "status": k.status,
                    "cooldown_until": k.cooldown_until,
                    "last_used": k.last_used,
                    "req_count": k.req_count,
                    "err_count": k.err_count,
                })
            })
            .collect();
        json!({
            "name": self.name,
            "provider_type": self.provider_type,
            "base_url": self.base_url,
            "timeout_s": self.timeout_s,
            "extra_headers": self.extra_headers,
            "round_robin": self.round_robin,
            "enabled": self.enabled,
            "alias_id": alias,
            "healthy": self.healthy(),
            "keys": keys,
        })
    }
}

/// Sleep helper kept here so retries can await without pulling tokio into the
/// call sites' imports.
pub async fn sleep_seconds(seconds: f64) {
    sleep_ms((seconds.max(0.0) * 1000.0) as u64).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(label: &str, weight: i64) -> ProviderKey {
        ProviderKey::new(label, format!("sk-{label}"), weight, true)
    }

    fn account(keys: Vec<ProviderKey>, rr: bool) -> ProviderAccount {
        ProviderAccount::new(
            "p",
            "openai",
            "https://x/v1",
            120.0,
            Default::default(),
            rr,
            true,
            keys,
            None,
        )
    }

    #[test]
    fn empty_secret_keys_never_rotate() {
        let acc = account(vec![ProviderKey::new("empty", "", 1, true)], true);
        assert!(!acc.healthy());
        assert!(acc.pick_key(&HashSet::new(), 1.0).0.is_none());
        // Whitespace is as unusable as empty.
        let acc = account(vec![ProviderKey::new("blank", "   ", 1, true)], true);
        assert!(acc.pick_key(&HashSet::new(), 1.0).0.is_none());
    }

    #[test]
    fn weighted_round_robin_matches_deficits() {
        let acc = account(vec![key("a", 1), key("b", 1), key("c", 2)], true);
        let mut picks = Vec::new();
        for _ in 0..8 {
            picks.push(acc.pick_key(&HashSet::new(), 1.0).0.unwrap().label);
        }
        // c has weight 2 of 4, so it wins four of eight rounds.
        assert_eq!(picks.iter().filter(|p| *p == "c").count(), 4);
        assert_eq!(picks.iter().filter(|p| *p == "a").count(), 2);
        assert_eq!(picks.iter().filter(|p| *p == "b").count(), 2);
    }

    #[test]
    fn sequential_mode_sticks_until_unavailable() {
        let acc = account(vec![key("a", 1), key("b", 1)], false);
        assert_eq!(acc.pick_key(&HashSet::new(), 1.0).0.unwrap().label, "a");
        assert_eq!(acc.pick_key(&HashSet::new(), 1.0).0.unwrap().label, "a");
        acc.update_key("a", |k| k.mark_cooling(30.0));
        assert_eq!(acc.pick_key(&HashSet::new(), 1.0).0.unwrap().label, "b");
    }

    #[test]
    fn excluded_keys_fall_back_to_the_full_pool() {
        let acc = account(vec![key("a", 1), key("b", 1)], true);
        let excluded: HashSet<String> = ["a".to_string(), "b".to_string()].into_iter().collect();
        // Every key excluded: the pool falls back rather than failing a pick.
        assert!(acc.pick_key(&excluded, 1.0).0.is_some());
        // One excluded: the other serves.
        let excluded: HashSet<String> = ["a".to_string()].into_iter().collect();
        assert_eq!(acc.pick_key(&excluded, 1.0).0.unwrap().label, "b");
    }

    #[test]
    fn cooldown_expires_and_the_key_revives() {
        let acc = account(vec![key("a", 1)], true);
        acc.update_key("a", |k| k.cooldown_until = monotonic() - 0.001);
        acc.update_key("a", |k| k.status = "cooling".into());
        assert!(acc.healthy());
        // A terminal invalid is not revived by a pick.
        acc.update_key("a", |k| k.mark_invalid(None));
        assert!(!acc.healthy());
        assert!(acc.pick_key(&HashSet::new(), 1.0).0.is_none());
        acc.update_key("a", |k| k.recover(true));
        assert!(acc.healthy());
    }

    #[test]
    fn healthy_requires_the_account_switch() {
        let acc = account(vec![key("a", 1)], true);
        assert!(acc.healthy());
        // `enabled` is immutable per account in this port; a rebuilt account
        // with the switch off must never report healthy.
        let off = ProviderAccount::new(
            "p",
            "openai",
            "",
            120.0,
            Default::default(),
            true,
            false,
            vec![key("a", 1)],
            None,
        );
        assert!(!off.healthy());
        assert!(off.pick_key(&HashSet::new(), 1.0).0.is_none());
    }

    #[test]
    fn any_error_cools_then_retires() {
        // A sibling key makes the cooling meaningful (AUDIT #627); the sole
        // key case is pinned below.
        let acc = account(vec![key("a", 1), key("b", 1)], true);
        acc.on_result(Some("a"), Some(500), None, FailoverMode::AnyError, 5);
        let k = acc.get_key("a").unwrap();
        assert_eq!((k.status.as_str(), k.err_count), ("cooling", 1));
        // Auth errors count double: two 401s reach the retirement threshold.
        let acc = account(vec![key("a", 1)], true);
        acc.on_result(Some("a"), Some(401), None, FailoverMode::AnyError, 4);
        acc.on_result(Some("a"), Some(401), None, FailoverMode::AnyError, 4);
        let k = acc.get_key("a").unwrap();
        assert_eq!(k.status, "invalid");
        assert!(k.cooldown_until > 0.0);
    }

    #[test]
    fn a_429_without_retry_after_leaves_the_key_alone() {
        let acc = account(vec![key("a", 1)], true);
        acc.on_result(Some("a"), Some(429), None, FailoverMode::AnyError, 5);
        let k = acc.get_key("a").unwrap();
        assert_eq!((k.status.as_str(), k.err_count), ("active", 0));
        // A 429 WITH a window is a quota statement and cools the key.
        acc.on_result(Some("a"), Some(429), Some(12.0), FailoverMode::Standard, 5);
        assert_eq!(acc.get_key("a").unwrap().status, "cooling");
    }

    #[test]
    fn available_at_looks_past_a_cooldown() {
        let acc = account(vec![key("a", 1)], true);
        acc.update_key("a", |k| k.mark_cooling(30.0));
        let now = monotonic();
        assert!(!acc.healthy());
        assert!(!acc.healthy_at(now + 5.0));
        assert!(acc.healthy_at(now + 31.0));
    }

    #[test]
    fn a_deployment_fault_leaves_the_only_live_key_active() {
        // Cooling exists to move the next pick to another key. With none
        // there is nothing to move to, and cooling the sole credential would
        // turn a deployment fault into a gateway-wide 503 (AUDIT #627).
        let acc = account(vec![key("a", 1)], true);
        acc.on_result(Some("a"), Some(500), None, FailoverMode::AnyError, 5);
        let k = acc.get_key("a").unwrap();
        assert_eq!((k.status.as_str(), k.err_count), ("active", 0));
        // A credential or quota signal is still the key's problem.
        acc.on_result(Some("a"), Some(401), None, FailoverMode::AnyError, 5);
        assert_eq!(acc.get_key("a").unwrap().status, "cooling");
    }

    #[test]
    fn a_deployment_fault_still_cools_a_key_with_a_live_sibling() {
        let acc = account(vec![key("a", 1), key("b", 1)], true);
        acc.on_result(Some("a"), Some(503), None, FailoverMode::AnyError, 5);
        assert_eq!(acc.get_key("a").unwrap().status, "cooling");
    }

    #[test]
    fn a_quota_window_still_cools_the_only_key() {
        let acc = account(vec![key("a", 1)], true);
        acc.on_result(Some("a"), Some(429), Some(12.0), FailoverMode::AnyError, 5);
        assert_eq!(acc.get_key("a").unwrap().status, "cooling");
    }

    #[test]
    fn probation_graduates_on_success() {
        let acc = account(vec![key("a", 1)], true);
        acc.update_key("a", |k| k.mark_recovered());
        acc.on_result(Some("a"), Some(200), None, FailoverMode::AnyError, 5);
        assert_eq!(acc.get_key("a").unwrap().status, "active");
    }

    #[test]
    fn explain_names_the_derived_state() {
        let acc = account(vec![key("a", 1)], true);
        assert_eq!(acc.get_key("a").unwrap().explain(), "a: active");
        acc.update_key("a", |k| k.mark_invalid(None));
        assert!(acc
            .get_key("a")
            .unwrap()
            .explain()
            .contains("retired until"));
        let mut k = ProviderKey::new("z", "s", 1, false);
        k.status = "disabled".into();
        assert!(k.explain().contains("disabled"));
    }
}
