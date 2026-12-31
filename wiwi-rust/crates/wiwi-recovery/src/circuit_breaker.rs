//! Port of `CircuitBreaker` — per-target failure streaks with a permanent
//! dead state.

use std::collections::{HashMap, HashSet};

/// Port of `CircuitBreaker` — per-target failure streak with exponential
/// backoff and a permanent-dead state. After a backoff window elapses the
/// target is unblocked but its streak persists, so the next trip waits
/// longer.
pub struct CircuitBreaker {
    base: f64,
    cap: f64,
    clock: Box<dyn Fn() -> f64 + Send + Sync>,
    streaks: HashMap<String, i64>,
    until: HashMap<String, f64>,
    dead: HashSet<String>,
}

impl CircuitBreaker {
    pub fn new(base_s: f64, cap_s: f64) -> Self {
        Self::with_clock(base_s, cap_s, Box::new(crate::clock::wall_clock))
    }

    /// `clock` mirrors the Python's injectable clock (tests use a fake).
    pub fn with_clock(base_s: f64, cap_s: f64, clock: Box<dyn Fn() -> f64 + Send + Sync>) -> Self {
        CircuitBreaker {
            base: base_s,
            cap: cap_s,
            clock,
            streaks: HashMap::new(),
            until: HashMap::new(),
            dead: HashSet::new(),
        }
    }

    pub fn trip(&mut self, target: impl Into<String>) {
        let target = target.into();
        let streak = self.streaks.get(&target).copied().unwrap_or(0) + 1;
        self.streaks.insert(target.clone(), streak);
        let window = self.cap.min(self.base * 2f64.powi((streak - 1) as i32));
        let until = (self.clock)() + window;
        self.until.insert(target, until);
    }

    pub fn clear(&mut self, target: &str) {
        self.streaks.remove(target);
        self.until.remove(target);
        self.dead.remove(target);
    }

    pub fn blocked(&self, target: &str) -> bool {
        if self.dead.contains(target) {
            return true;
        }
        (self.clock)() < self.until.get(target).copied().unwrap_or(0.0)
    }

    pub fn dead(&self, target: &str) -> bool {
        self.dead.contains(target)
    }

    pub fn mark_dead(&mut self, target: impl Into<String>) {
        self.dead.insert(target.into());
    }

    pub fn streak(&self, target: &str) -> i64 {
        self.streaks.get(target).copied().unwrap_or(0)
    }
}

#[cfg(test)]
mod tests;
