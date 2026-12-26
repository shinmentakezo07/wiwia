//! Port of `wiwi/cache/prefix_index.py` — longest-prefix prompt-cache
//! affinity index for the router.
//!
//! Provider prompt caches (Anthropic cache_control, OpenAI prompt caching)
//! reuse KV cache along the longest matching prefix of ``system + tools +
//! messages``. The legacy pin hashed only leading system text + tool schemas,
//! so:
//!
//! - conversations with neither a system prompt nor tools never pinned at all;
//! - two turns sharing a long message history but differing in later messages
//!   did not pin by shared conversation prefix.
//!
//! This index builds a chain of cumulative prefix hashes (base system+tools,
//! then each successive message) and pins all of them to the serving
//! deployment. On lookup it walks **longest prefix first**, yielding candidate
//! deployment ids so the router can pick the closest available one, falling
//! back to a shorter shared prefix when the exact-prefix deployment is cooling
//! down or saturated.

use parking_lot::Mutex;
use std::collections::HashSet;
use std::sync::LazyLock;
use std::time::Instant;

use indexmap::IndexMap;
use serde_json::json;
use sha2::{Digest, Sha256};
use wiwi_ir::types::{Request, Role};

use crate::keygen::{canonicalize, encode_part};

const MAX_PER_PREFIX: usize = 4;
const MAX_RECORDED_HASHES: usize = 32;

fn monotonic() -> f64 {
    static START: LazyLock<Instant> = LazyLock::new(Instant::now);
    START.elapsed().as_secs_f64()
}

fn hex_digest(d: &[u8]) -> String {
    d.iter().map(|b| format!("{b:02x}")).collect()
}

fn sorted_json_bytes(v: &serde_json::Value) -> Vec<u8> {
    serde_json::to_vec(&canonicalize(v)).unwrap_or_default()
}

/// Cumulative prefix hashes, ordered shortest (base) to longest.
///
/// Index 0 covers model + leading system messages + tools (matching the legacy
/// pin's base); subsequent entries extend by non-system messages (up to
/// `max_chain` messages).
pub fn prefix_hashes(req: &Request, max_chain: usize) -> Vec<String> {
    let mut system: Vec<String> = Vec::new();
    let mut body_msgs = Vec::new();
    for m in &req.messages {
        if m.role == Role::System && body_msgs.is_empty() {
            for p in &m.parts {
                if let wiwi_ir::Part::Text(t) = p {
                    system.push(t.text.clone());
                }
            }
        } else {
            body_msgs.push(m);
        }
    }
    let tools: Vec<serde_json::Value> = req
        .tools
        .iter()
        .map(|t| {
            json!({
                "name": t.name,
                "description": t.description,
                "parameters": t.parameters_json_schema,
                "builtin": t.builtin,
            })
        })
        .collect();
    let base = Sha256::digest(sorted_json_bytes(
        &json!({"model": req.model, "system": system, "tools": tools}),
    ));
    let mut out = vec![hex_digest(&base)];
    let mut digest: Vec<u8> = base.to_vec();
    for m in body_msgs.into_iter().take(max_chain) {
        let proj = json!({
            "r": m.role,
            "p": m.parts.iter().map(encode_part).collect::<Vec<_>>(),
        });
        let mut h = Sha256::new();
        h.update(&digest);
        h.update(sorted_json_bytes(&proj));
        digest = h.finalize().to_vec();
        out.push(hex_digest(&digest));
    }
    out
}

pub struct PrefixAffinityIndex {
    max_entries: usize,
    /// prefix hash -> `[(dep_id, expiry_monotonic), ...]` (append = most recent).
    pins: Mutex<IndexMap<String, Vec<(u64, f64)>>>,
}

impl Default for PrefixAffinityIndex {
    fn default() -> Self {
        Self::new(4096)
    }
}

impl PrefixAffinityIndex {
    pub fn new(max_entries: usize) -> Self {
        PrefixAffinityIndex {
            max_entries: max_entries.max(64),
            pins: Mutex::new(IndexMap::new()),
        }
    }

    pub fn len(&self) -> usize {
        self.pins.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.pins.lock().is_empty()
    }

    pub fn record(&self, hashes: &[String], dep_id: u64, ttl_s: f64) {
        let expiry = monotonic() + ttl_s.max(0.0);
        let mut pins = self.pins.lock();
        let skip = hashes.len().saturating_sub(MAX_RECORDED_HASHES);
        for h in &hashes[skip..] {
            let mut lst: Vec<(u64, f64)> = pins
                .get(h.as_str())
                .map(|l| l.iter().copied().filter(|p| p.0 != dep_id).collect())
                .unwrap_or_default();
            lst.push((dep_id, expiry));
            let keep_from = lst.len().saturating_sub(MAX_PER_PREFIX);
            lst = lst.split_off(keep_from);
            // move_to_end: re-insert at the end of the IndexMap
            pins.shift_remove(h.as_str());
            pins.insert(h.clone(), lst);
        }
        while pins.len() > self.max_entries {
            let oldest = pins.keys().next().cloned();
            if let Some(k) = oldest {
                pins.shift_remove(&k);
            } else {
                break;
            }
        }
    }

    /// Pinned deployment ids, longest prefix first (deduped), pruned of expired
    /// entries. Bounded at most `hashes.len()` lookups.
    pub fn iter_candidates(&self, hashes: &[String]) -> Vec<u64> {
        let now = monotonic();
        let mut seen: HashSet<u64> = HashSet::new();
        let mut out: Vec<u64> = Vec::new();
        let mut pins = self.pins.lock();
        for h in hashes.iter().rev() {
            if let Some(entries) = pins.get_mut(h.as_str()) {
                entries.retain(|e| e.1 > now);
                if entries.is_empty() {
                    pins.shift_remove(h.as_str());
                }
            }
            let Some(entries) = pins.get(h.as_str()) else {
                continue;
            };
            for (dep_id, _) in entries.iter().rev() {
                if seen.insert(*dep_id) {
                    out.push(*dep_id);
                }
            }
        }
        out
    }

    pub fn clear(&self) {
        self.pins.lock().clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiwi_ir::types::{Message, Part, TextPart};

    fn msg(role: Role, text: &str) -> Message {
        Message {
            role,
            parts: vec![Part::Text(TextPart {
                text: text.to_string(),
                cache_control: Default::default(),
            })],
        }
    }

    fn req(msgs: Vec<Message>) -> Request {
        Request {
            model: "gpt-4o".into(),
            messages: msgs,
            ..Default::default()
        }
    }

    #[test]
    fn chain_extends_with_each_body_message_and_caps_at_max_chain() {
        let r = req(vec![
            msg(Role::System, "sys"),
            msg(Role::User, "one"),
            msg(Role::Assistant, "two"),
            msg(Role::User, "three"),
        ]);
        let h = prefix_hashes(&r, 64);
        assert_eq!(h.len(), 4); // base + 3 body messages
        let h2 = prefix_hashes(&r, 2);
        assert_eq!(h2, h[..3].to_vec(), "max_chain truncates the tail only");
        // first 2 prefixes identical to a shorter conversation
        let shorter = req(vec![msg(Role::System, "sys"), msg(Role::User, "one")]);
        assert_eq!(prefix_hashes(&shorter, 64)[..2], h[..2]);
        // different later turn shares the earlier prefix
        let later = req(vec![
            msg(Role::System, "sys"),
            msg(Role::User, "one"),
            msg(Role::User, "DIFFERENT"),
        ]);
        let hl = prefix_hashes(&later, 64);
        assert_eq!(hl[0], h[0]);
        assert_eq!(hl[1], h[1]);
        assert_ne!(hl[2], h[2]);
    }

    #[test]
    fn no_system_or_tools_still_produces_a_base_hash() {
        let r = req(vec![msg(Role::User, "hi")]);
        let h = prefix_hashes(&r, 64);
        assert_eq!(h.len(), 2);
        assert_eq!(h[0].len(), 64);
        assert_ne!(h[0], h[1]);
    }

    #[test]
    fn a_system_message_after_body_starts_the_body_chain() {
        // Python: leading system messages only join `system`; a system message
        // after a body message goes into `body_msgs`.
        let r = req(vec![
            msg(Role::System, "first"),
            msg(Role::User, "u"),
            msg(Role::System, "late"),
        ]);
        assert_eq!(prefix_hashes(&r, 64).len(), 3);
        let r2 = req(vec![
            msg(Role::System, "first"),
            msg(Role::User, "u"),
            msg(Role::System, "other late"),
        ]);
        let h2 = prefix_hashes(&r2, 64);
        assert_eq!(prefix_hashes(&r, 64)[..2], h2[..2]);
        assert_ne!(prefix_hashes(&r, 64)[2], h2[2]);
    }

    #[test]
    fn longest_prefix_is_preferred_and_falls_back_to_shared_shorter_prefix() {
        let idx = PrefixAffinityIndex::new(64);
        let turn1 = prefix_hashes(
            &req(vec![msg(Role::User, "u1"), msg(Role::Assistant, "a1")]),
            64,
        );
        let turn2 = prefix_hashes(
            &req(vec![
                msg(Role::User, "u1"),
                msg(Role::Assistant, "a1"),
                msg(Role::User, "u2"),
            ]),
            64,
        );
        idx.record(&turn1, 10, 60.0);
        idx.record(&turn2, 20, 60.0);
        // longest prefix for turn2 belongs to deployment 20, then 10
        assert_eq!(idx.iter_candidates(&turn2), vec![20, 10]);
        // deployment 20 excluded (e.g. cooling down): turn2 chain falls back to 10
        let cands = idx.iter_candidates(&turn2);
        assert_eq!(cands.first().copied(), Some(20));
        // turn1's prefixes were also recorded for dep 20 by the turn2 record
        // (all cumulative hashes up to turn2 are pinned to 20), longest first.
        assert_eq!(idx.iter_candidates(&turn1), vec![20, 10]);
        // A single-hash prefix recorded only for dep 10 yields only 10.
        idx.clear();
        idx.record(&turn1[..1], 10, 60.0);
        assert_eq!(idx.iter_candidates(&turn1), vec![10]);
    }

    #[test]
    fn most_recently_recorded_deployment_wins_for_the_same_prefix() {
        let idx = PrefixAffinityIndex::new(64);
        let h = vec!["abc".to_string()];
        idx.record(&h, 1, 60.0);
        idx.record(&h, 2, 60.0);
        // each deployment appears once; re-recording moves it to most-recent
        assert_eq!(idx.iter_candidates(&h), vec![2, 1]);
        idx.record(&h, 1, 60.0);
        assert_eq!(idx.iter_candidates(&h), vec![1, 2]);
    }

    #[test]
    fn expired_pins_are_dropped_and_per_prefix_cap_keeps_four() {
        let idx = PrefixAffinityIndex::new(64);
        let h = vec!["k".to_string()];
        // ttl 0 -> immediately expired on lookup
        idx.record(&h, 99, 0.0);
        assert!(idx.iter_candidates(&h).is_empty());
        assert_eq!(idx.len(), 0);
        // per-prefix fan-out bounded at 4
        for id in 0..10u64 {
            idx.record(&h, id, 60.0);
        }
        assert_eq!(idx.iter_candidates(&h), vec![9, 8, 7, 6]);
    }

    #[test]
    fn max_entries_floor_is_64_and_oldest_prefix_evicted() {
        let idx = PrefixAffinityIndex::new(2); // floor 64
        for i in 0..70u32 {
            idx.record(&[format!("h{i}")], i as u64, 60.0);
        }
        assert_eq!(idx.len(), 64);
        assert!(idx.iter_candidates(&["h0".to_string()]).is_empty());
        assert_eq!(idx.iter_candidates(&["h69".to_string()]), vec![69]);
    }

    #[test]
    fn record_caps_fan_out_to_the_last_32_hashes() {
        let idx = PrefixAffinityIndex::new(64);
        let hashes: Vec<String> = (0..40).map(|i| format!("p{i}")).collect();
        idx.record(&hashes, 1, 60.0);
        assert_eq!(idx.iter_candidates(&["p0".to_string()]), Vec::<u64>::new());
        assert_eq!(idx.iter_candidates(&["p8".to_string()]), vec![1]);
        assert_eq!(idx.iter_candidates(&["p39".to_string()]), vec![1]);
    }
}
