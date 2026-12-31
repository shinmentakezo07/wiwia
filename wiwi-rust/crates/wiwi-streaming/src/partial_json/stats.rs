//! Process-wide repair-counter bookkeeping.

use super::*;

static HEAL_COUNTS: LazyLock<Mutex<BTreeMap<String, i64>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

fn heal_counts() -> &'static Mutex<BTreeMap<String, i64>> {
    &HEAL_COUNTS
}

// Test-build opt-in for the process-wide heal counters. Cargo's parallel
// harness runs sibling repair tests on other threads of this same process,
// and their `record_heal` writes leak into the reset-then-assert windows
// of the two heal-stats tests below (AUDIT #802). In test builds recording
// is per-thread opt-in (default off); production builds record
// unconditionally - everything in this block is `#[cfg(test)]`.
#[cfg(test)]
thread_local! {
    static RECORD_HEAL_STATS: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

/// RAII opt-in guard for `RECORD_HEAL_STATS`: the heal-stats tests hold
/// this alongside `HEAL_TEST_LOCK` so only their own repairs reach the
/// counters.
#[cfg(test)]
pub(super) struct HealStatsRecorder;

#[cfg(test)]
impl HealStatsRecorder {
    pub(super) fn enable() -> Self {
        RECORD_HEAL_STATS.with(|f| f.set(true));
        HealStatsRecorder
    }
}

#[cfg(test)]
impl Drop for HealStatsRecorder {
    fn drop(&mut self) {
        RECORD_HEAL_STATS.with(|f| f.set(false));
    }
}

/// Port of `_record_heal` — increment each distinct category by 1 per repair
/// attempt (never per occurrence).
pub(super) fn record_heal(categories: &BTreeSet<String>) {
    if categories.is_empty() {
        return;
    }
    // AUDIT #802: in test builds only threads holding HealStatsRecorder
    // record (see RECORD_HEAL_STATS above), so parallel repair tests cannot
    // pollute the heal-stats assertions; production builds record
    // unconditionally.
    #[cfg(test)]
    if !RECORD_HEAL_STATS.with(|f| f.get()) {
        return;
    }
    let mut counts = heal_counts().lock();
    for cat in categories {
        *counts.entry(cat.clone()).or_insert(0) += 1;
    }
}

/// Port of `heal_stats` — snapshot of the process-wide repair counters.
pub fn heal_stats() -> BTreeMap<String, i64> {
    heal_counts().lock().clone()
}

/// Port of `reset_heal_stats` — clear the repair counters.
pub fn reset_heal_stats() {
    heal_counts().lock().clear();
}
