//! Port of `wiwi/state_machines.py` — explicit, observational state machines
//! for the gateway's implicit lifecycles. See `docs/STATE_MACHINES.md` for the
//! inventory and why each one is observational (never gating behaviour).
//!
//! An illegal `(state, event)` pair is counted and logged, and leaves the
//! instance's tracked state unchanged; callers ignore the return value or use
//! it only for diagnostics. Derived state helpers (`response_state` etc.) do
//! pure field-based derivation with zero per-instance tracking, safe for hot
//! paths.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::LazyLock;

use indexmap::IndexMap;
use parking_lot::Mutex;
use serde_json::{json, Map, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Transition {
    pub src: &'static str,
    pub event: &'static str,
    pub dst: &'static str,
}

const fn t(src: &'static str, event: &'static str, dst: &'static str) -> Transition {
    Transition { src, event, dst }
}

struct Inner {
    states: IndexMap<String, &'static str>,
    /// Bounded per-instance history (max 8 entries, matching Python's deque).
    history: HashMap<String, VecDeque<(String, String, String)>>,
    illegal: u64,
}

/// A declarative, observational finite state machine.
pub struct StateMachine {
    name: &'static str,
    states: Vec<&'static str>,
    initial: &'static str,
    transitions: Vec<Transition>,
    max_instances: usize,
    by_event: HashMap<(&'static str, &'static str), &'static str>,
    inner: Mutex<Inner>,
}

impl StateMachine {
    pub fn new(
        name: &'static str,
        states: &[&'static str],
        initial: &'static str,
        transitions: &[Transition],
        max_instances: usize,
    ) -> Self {
        let mut by_event = HashMap::new();
        for tr in transitions {
            by_event.insert((tr.src, tr.event), tr.dst);
        }
        StateMachine {
            name,
            states: states.to_vec(),
            initial,
            transitions: transitions.to_vec(),
            max_instances,
            by_event,
            inner: Mutex::new(Inner {
                states: IndexMap::new(),
                history: HashMap::new(),
                illegal: 0,
            }),
        }
    }

    pub fn name(&self) -> &'static str {
        self.name
    }

    pub fn initial(&self) -> &'static str {
        self.initial
    }

    fn current_state(&self, inner: &Inner, instance: &str) -> &'static str {
        inner.states.get(instance).copied().unwrap_or(self.initial)
    }

    pub fn state(&self, instance: &str) -> String {
        let inner = self.inner.lock();
        self.current_state(&inner, instance).to_string()
    }

    pub fn fire(&self, event: &str, instance: &str) -> String {
        self.fire_with(event, instance, &Map::new())
    }

    pub fn fire_with(&self, event: &str, instance: &str, fields: &Map<String, Value>) -> String {
        let (current, next, illegal) = {
            let mut inner = self.inner.lock();
            let current = self.current_state(&inner, instance);
            match self.by_event.get(&(current, event)).copied() {
                None => {
                    inner.illegal += 1;
                    (current.to_string(), None, true)
                }
                Some(dst) => {
                    if !inner.states.contains_key(instance)
                        && inner.states.len() >= self.max_instances
                    {
                        if let Some(oldest) = inner.states.keys().next().cloned() {
                            inner.states.shift_remove(&oldest);
                            inner.history.remove(&oldest);
                        }
                    }
                    inner.states.insert(instance.to_string(), dst);
                    let hist = inner.history.entry(instance.to_string()).or_default();
                    hist.push_back((current.to_string(), event.to_string(), dst.to_string()));
                    while hist.len() > 8 {
                        hist.pop_front();
                    }
                    (current.to_string(), Some(dst), false)
                }
            }
        };
        let to_state = next.unwrap_or(current.as_str()).to_string();
        if illegal {
            tracing::warn!(machine = %self.name, instance = %instance, transition = %event, state = %current, to = %to_state, extra = ?fields, "state_machine.illegal");
            current
        } else {
            tracing::debug!(machine = %self.name, instance = %instance, transition = %event, state = %current, to = %to_state, extra = ?fields, "state_machine.transition");
            to_state
        }
    }

    pub fn explain(&self, instance: &str) -> Value {
        let inner = self.inner.lock();
        let mut states = self.states.clone();
        states.sort();
        let history: Vec<Value> = inner
            .history
            .get(instance)
            .map(|dq| {
                dq.iter()
                    .map(|(a, b, c)| transition_json(a, b, c))
                    .collect()
            })
            .unwrap_or_default();
        let transitions: Vec<Value> = self
            .transitions
            .iter()
            .map(|tr| transition_json(tr.src, tr.event, tr.dst))
            .collect();
        json!({
            "machine": self.name,
            "instance": instance,
            "state": self.current_state(&inner, instance),
            "history": history,
            "states": states,
            "transitions": transitions,
            "illegal": inner.illegal,
        })
    }

    pub fn snapshot(&self) -> BTreeMap<String, String> {
        let inner = self.inner.lock();
        inner
            .states
            .iter()
            .map(|(k, v)| (k.clone(), (*v).to_string()))
            .collect()
    }

    pub fn illegal_count(&self) -> u64 {
        self.inner.lock().illegal
    }
}

// -- declarations -----------------------------------------------------------

fn transition_json(src: &str, event: &str, dst: &str) -> Value {
    json!({"from": src, "event": event, "to": dst})
}

fn declare(
    name: &'static str,
    states: &[&'static str],
    initial: &'static str,
    transitions: &[Transition],
) -> StateMachine {
    StateMachine::new(name, states, initial, transitions, 4096)
}

pub static DEPLOYMENT: LazyLock<StateMachine> = LazyLock::new(|| {
    declare(
        "deployment",
        &[
            "absent",
            "ready",
            "degraded",
            "cooling",
            "probation",
            "retired",
        ],
        "absent",
        &[
            t("absent", "add", "ready"),
            t("ready", "fail", "degraded"),
            t("degraded", "fail", "cooling"),
            t("degraded", "success", "ready"),
            t("cooling", "expire", "probation"),
            t("cooling", "success", "ready"),
            t("probation", "success", "ready"),
            t("probation", "fail", "cooling"),
            t("ready", "retire", "retired"),
            t("degraded", "retire", "retired"),
            t("cooling", "retire", "retired"),
            t("probation", "retire", "retired"),
        ],
    )
});

pub static KEY: LazyLock<StateMachine> = LazyLock::new(|| {
    declare(
        "key",
        &["active", "cooling", "invalid", "disabled", "probation"],
        "active",
        &[
            t("active", "cool", "cooling"),
            t("active", "invalidate", "invalid"),
            t("active", "disable", "disabled"),
            t("cooling", "recover", "active"),
            t("cooling", "invalidate", "invalid"),
            t("invalid", "recover", "probation"),
            t("probation", "success", "active"),
            t("probation", "fail", "cooling"),
            t("disabled", "enable", "active"),
        ],
    )
});

pub static BUDGET: LazyLock<StateMachine> = LazyLock::new(|| {
    declare(
        "budget",
        &["idle", "reserved", "settled", "released", "refused"],
        "idle",
        &[
            t("idle", "reserve", "reserved"),
            t("idle", "refuse", "refused"),
            t("reserved", "settle", "settled"),
            t("reserved", "release", "released"),
            t("reserved", "stale", "released"),
            t("settled", "reserve", "reserved"),
            t("released", "reserve", "reserved"),
            t("refused", "reserve", "reserved"),
        ],
    )
});

pub static OAUTH: LazyLock<StateMachine> = LazyLock::new(|| {
    declare(
        "oauth",
        &["idle", "pending", "connected", "error", "expired"],
        "idle",
        &[
            t("idle", "start", "pending"),
            t("pending", "callback_ok", "connected"),
            t("pending", "callback_error", "error"),
            t("pending", "expire", "expired"),
            t("connected", "disconnect", "idle"),
            t("error", "start", "pending"),
            t("expired", "start", "pending"),
        ],
    )
});

pub static RESPONSE: LazyLock<StateMachine> = LazyLock::new(|| {
    declare(
        "response",
        &["absent", "stored", "expired", "deleted"],
        "absent",
        &[
            t("absent", "put", "stored"),
            t("stored", "put", "stored"),
            t("stored", "expire", "expired"),
            t("expired", "expire", "expired"),
            t("stored", "delete", "deleted"),
            t("expired", "delete", "deleted"),
            t("deleted", "put", "stored"),
        ],
    )
});

pub static JOURNAL: LazyLock<StateMachine> = LazyLock::new(|| {
    declare(
        "journal",
        &["absent", "recording", "complete", "abandoned"],
        "absent",
        &[
            t("absent", "begin", "recording"),
            t("recording", "complete", "complete"),
            t("recording", "abort", "abandoned"),
            t("complete", "replay", "complete"),
            t("abandoned", "replay", "abandoned"),
            t("complete", "begin", "recording"),
        ],
    )
});

pub static HEALER: LazyLock<StateMachine> = LazyLock::new(|| {
    declare(
        "healer_probe",
        &["idle", "probing", "ready", "backing_off"],
        "idle",
        &[
            t("idle", "probe", "probing"),
            t("probing", "ok", "ready"),
            t("probing", "fail", "backing_off"),
            t("backing_off", "tick", "probing"),
            t("ready", "fail", "backing_off"),
        ],
    )
});

pub static SESSION: LazyLock<StateMachine> = LazyLock::new(|| {
    declare(
        "session",
        &["anonymous", "authenticated", "expired"],
        "anonymous",
        &[
            t("anonymous", "login", "authenticated"),
            t("authenticated", "logout", "anonymous"),
            t("authenticated", "expire", "expired"),
            t("expired", "login", "authenticated"),
        ],
    )
});

pub static CONFIG_OVERLAY: LazyLock<StateMachine> = LazyLock::new(|| {
    declare(
        "config_overlay",
        &["absent", "loaded"],
        "absent",
        &[
            t("absent", "load", "loaded"),
            t("loaded", "update", "loaded"),
            t("loaded", "clear", "absent"),
        ],
    )
});

pub static MACHINES: LazyLock<Vec<&'static StateMachine>> = LazyLock::new(|| {
    vec![
        &DEPLOYMENT,
        &KEY,
        &BUDGET,
        &OAUTH,
        &RESPONSE,
        &JOURNAL,
        &HEALER,
        &SESSION,
        &CONFIG_OVERLAY,
    ]
});

pub fn snapshot_all() -> Map<String, Value> {
    let mut out = Map::new();
    for m in MACHINES.iter() {
        let current: Map<String, Value> = m
            .snapshot()
            .into_iter()
            .map(|(k, v)| (k, Value::String(v)))
            .collect();
        out.insert(
            m.name().to_string(),
            json!({"current": Value::Object(current), "illegal": m.illegal_count()}),
        );
    }
    out
}

// -- derived states (no tracking, safe for hot paths) -----------------------

/// Derive a deployment's lifecycle state from its cooldown/probation/failure
/// fields (`cooldown_until`, `probation`, `last_fail: Option<f64>` — the last
/// entry of Python's `dep.fails`). `now` is wall-clock unix seconds.
pub fn deployment_state(
    cooldown_until: f64,
    probation: bool,
    last_fail: Option<f64>,
    now: f64,
) -> &'static str {
    if cooldown_until > now {
        return "cooling";
    }
    if probation {
        return "probation";
    }
    if last_fail.is_some_and(|ts| ts > now - 60.0) {
        return "degraded";
    }
    "ready"
}

/// Derive a key's reservation state from an `AuthInfo` snapshot.
pub fn budget_state(
    disabled: bool,
    budget_reserved: f64,
    spend_to_date: f64,
    max_budget: Option<f64>,
) -> &'static str {
    if disabled {
        return "disabled";
    }
    if budget_reserved > 0.0 {
        return "reserved";
    }
    if max_budget.is_some_and(|mb| spend_to_date >= mb) {
        return "exhausted";
    }
    "idle"
}

/// Derive a pending OAuth session's state (`pending`/`expired`/`absent`) from
/// its JSON session object (`created_at`, `ttl_s`).
pub fn oauth_state(session: Option<&Value>, now: f64) -> &'static str {
    let Some(s) = session else {
        return "absent";
    };
    if s.is_null() || s.as_object().is_some_and(|m| m.is_empty()) {
        return "absent";
    }
    let created = s.get("created_at").and_then(Value::as_f64).unwrap_or(now);
    let ttl = s.get("ttl_s").and_then(Value::as_f64).unwrap_or(600.0);
    if now - created <= ttl {
        "pending"
    } else {
        "expired"
    }
}

/// Derive a stored response's readability (`stored`/`expired`).
/// Non-positive `ttl_s` never expires (Python: `if ttl_s > 0 and ...`).
pub fn response_state(created_at: f64, ttl_s: f64, now: f64) -> &'static str {
    if ttl_s > 0.0 && now - created_at > ttl_s {
        "expired"
    } else {
        "stored"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_machine_walks_legal_edges_and_rejects_illegal_ones() {
        let sm = StateMachine::new(
            "test_machine",
            &["a", "b", "c"],
            "a",
            &[t("a", "go", "b"), t("b", "go", "c")],
            64,
        );
        assert_eq!(sm.state("x"), "a");
        assert_eq!(sm.fire("go", "x"), "b");
        assert_eq!(sm.fire("go", "x"), "c");
        // Illegal from terminal state: state unchanged, illegal counter bumped.
        assert_eq!(sm.fire("go", "x"), "c");
        assert_eq!(sm.illegal_count(), 1);
        assert_eq!(sm.state("x"), "c");
        // Other instances are independent.
        assert_eq!(sm.state("y"), "a");
        let ex = sm.explain("x");
        assert_eq!(ex["machine"], "test_machine");
        assert_eq!(ex["state"], "c");
        assert_eq!(ex["states"], json!(["a", "b", "c"]));
        assert_eq!(ex["illegal"], 1);
        assert_eq!(ex["history"].as_array().unwrap().len(), 2);
        assert_eq!(
            ex["history"][0],
            json!({"from": "a", "event": "go", "to": "b"})
        );
        assert_eq!(sm.snapshot().get("y"), None);
    }

    #[test]
    fn history_is_capped_at_eight_and_instances_bounded_by_max_instances() {
        let sm = StateMachine::new(
            "bounded",
            &["s0", "s1"],
            "s0",
            &[t("s0", "flip", "s1"), t("s1", "flip", "s0")],
            2,
        );
        for _ in 0..20 {
            sm.fire("flip", "i0");
        }
        assert_eq!(sm.explain("i0")["history"].as_array().unwrap().len(), 8);
        sm.fire("flip", "i1");
        sm.fire("flip", "i2"); // evicts the oldest instance i0
        assert_eq!(sm.state("i0"), "s0", "evicted instance resets to initial");
        assert_eq!(sm.state("i2"), "s1");
        assert_eq!(sm.snapshot().len(), 2);
    }

    #[test]
    fn all_nine_declarations_match_python_names_and_transitions() {
        assert_eq!(MACHINES.len(), 9);
        assert_eq!(DEPLOYMENT.initial(), "absent");
        assert_eq!(KEY.name(), "key");
        assert_eq!(BUDGET.fire("reserve", "b1"), "reserved");
        assert_eq!(OAUTH.name(), "oauth");
        assert_eq!(JOURNAL.fire("begin", "j1"), "recording");
        assert_eq!(HEALER.name(), "healer_probe");
        assert_eq!(SESSION.state("s"), "anonymous");
        assert_eq!(CONFIG_OVERLAY.fire("load", "c1"), "loaded");
        let all = snapshot_all();
        assert_eq!(all.len(), 9);
        assert!(all.contains_key("healer_probe"));
    }

    #[test]
    fn derived_states_match_python_rules() {
        assert_eq!(deployment_state(150.0, false, None, 100.0), "cooling");
        assert_eq!(deployment_state(0.0, true, Some(99.0), 100.0), "probation");
        assert_eq!(deployment_state(0.0, false, Some(50.0), 100.0), "degraded");
        assert_eq!(deployment_state(0.0, false, Some(10.0), 100.0), "ready");
        assert_eq!(deployment_state(0.0, false, None, 100.0), "ready");

        assert_eq!(budget_state(true, 10.0, 5.0, Some(4.0)), "disabled");
        assert_eq!(budget_state(false, 0.1, 5.0, Some(4.0)), "reserved");
        assert_eq!(budget_state(false, 0.0, 5.0, Some(5.0)), "exhausted");
        assert_eq!(budget_state(false, 0.0, 4.0, Some(5.0)), "idle");
        assert_eq!(budget_state(false, 0.0, 4.0, None), "idle");

        assert_eq!(oauth_state(None, 100.0), "absent");
        assert_eq!(oauth_state(Some(&json!({})), 100.0), "absent");
        assert_eq!(
            oauth_state(Some(&json!({"created_at": 95.0, "ttl_s": 10.0})), 100.0),
            "pending"
        );
        assert_eq!(
            oauth_state(Some(&json!({"created_at": 80.0, "ttl_s": 10.0})), 100.0),
            "expired"
        );
        // Missing created_at defaults to `now` -> age 0 -> pending.
        assert_eq!(oauth_state(Some(&json!({"ttl_s": 10.0})), 100.0), "pending");

        assert_eq!(response_state(100.0, 3600.0, 110.0), "stored");
        assert_eq!(response_state(100.0, 10.0, 110.0), "stored");
        assert_eq!(response_state(100.0, 10.0, 110.001), "expired");
        assert_eq!(response_state(100.0, 0.0, 999999.0), "stored");
        assert_eq!(response_state(100.0, -1.0, 999999.0), "stored");
    }
}
