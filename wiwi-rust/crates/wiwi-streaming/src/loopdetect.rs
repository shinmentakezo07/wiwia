//! Port of `wiwi/streaming/loopdetect.py` — incremental repetition detector
//! for streaming text.
//!
//! The gateway aborts a stream when the model starts emitting the same content
//! over and over — a degenerate loop that would otherwise run until the token
//! limit or the client's patience runs out.
//!
//! The naive check ("is the whole window periodic?") is O(n²) in the window
//! size and was previously run on **every chunk** once the window filled,
//! which cost hundreds of microseconds per chunk at the shipped
//! `stream_loop_limit` of 100. Its replacement keeps those semantics for short
//! periods — where real degenerate loops live — while doing O(1) work per
//! chunk.
//!
//! Detection model: for each candidate period `p` (1..[`MAX_LOOP_PERIOD`])
//! track the length of the run of consecutive chunks that each equal the chunk
//! `p` positions back. When a run reaches `limit - p`, the window is periodic
//! with period `p`, which is exactly the condition the old full-window scan
//! raised on.
//!
//! The period cap is deliberate: covering arbitrary periods would require the
//! quadratic scan back. It is set to [`MAX_LOOP_PERIOD`] (32), which covers
//! the two shapes runaway decoding actually produces — a single chunk
//! repeated, and a sentence/paragraph restated (10-40 wire chunks). The
//! previous cap of 8 missed the second entirely (AUDIT #280).
//!
//! Callers must feed **all** generated text, not just visible text: a model
//! can run away inside its reasoning trace, and a detector fed only
//! `TextDelta` sees nothing (AUDIT #280). `feed` is chunk-type-agnostic, so
//! the gateway hands it thinking deltas too.

use std::collections::VecDeque;

/// Longest repetition period detected. Bounds per-token work to this many
/// comparisons. The old cap of 8 covered only "the same token/word over and
/// over" and missed the commonest runaway shape — the model restating the
/// *same sentence or paragraph*, which is 10-40 chunks on the wire. Periods
/// 9..20 were silently undetected, so a model stuck repeating a one-line
/// apology ran to the token limit while the detector reported nothing
/// (AUDIT #280). 32 covers that whole class at a cost of 32 integer compares
/// per chunk, which is still far below the per-chunk JSON/SSE work it guards.
pub const MAX_LOOP_PERIOD: usize = 32;

/// Fewest repeats at any period that count as evidence of a loop. A single
/// confirming repetition is a coincidence, not a runaway decode: two chunks
/// that happen to match 30 apart are ordinary prose, and aborting the stream
/// there truncates a healthy answer. Three means the periodic pattern has
/// been traversed four times, which is the shape a real loop shows. Only ever
/// binds for periods within a couple of `stream_loop_limit` of it (at the
/// shipped limit of 100 the arithmetic floor is 68), so the documented
/// semantics — the limit decides how many repeats are required — hold where
/// they matter (AUDIT #481).
pub const MIN_LOOP_REPEATS: i64 = 3;

/// Port of `LoopDetector` — detect `limit` consecutive repetitions of a
/// short-period pattern.
///
/// Feed each text fragment with [`feed`](Self::feed); it returns `true` once
/// the stream is repeating and should be aborted. Safe to construct with
/// `limit <= 0`, which disables detection (every feed returns `false`).
#[derive(Debug)]
pub struct LoopDetector {
    limit: i64,
    max_period: usize,
    /// Bounded recent-chunk window (`deque(maxlen=MAX_LOOP_PERIOD)` in the
    /// Python; the bound is enforced on push).
    recent: VecDeque<String>,
    /// runs[p] = length of the current run of chunks equal to the chunk p
    /// positions back. Index 0 unused (a 0-lag comparison is always true).
    runs: Vec<i64>,
}

impl LoopDetector {
    pub fn new(limit: i64) -> Self {
        let limit = limit.max(0);
        if limit <= 0 {
            return LoopDetector {
                limit,
                max_period: 0,
                recent: VecDeque::with_capacity(1),
                runs: Vec::new(),
            };
        }
        // Coverage is a property of the detector, not of the configured
        // limit: any period up to MAX_LOOP_PERIOD must be detectable, and the
        // limit only decides how many repeats are required. The old code
        // capped the period at `limit // 2` (and at the constant, then 8), so
        // a small `stream_loop_limit` silently *narrowed period coverage* —
        // limit=20 could only ever see periods 1..8 — while a larger one
        // widened it. That is backwards from the knob's documented meaning
        // (AUDIT #280).
        LoopDetector {
            limit,
            max_period: MAX_LOOP_PERIOD,
            // The window must hold every lag we read: `recent[n - p]` with
            // p == max_period must still be a live element, not one evicted
            // by the append below. Exactly max_period is therefore both
            // necessary and sufficient.
            recent: VecDeque::with_capacity(MAX_LOOP_PERIOD),
            runs: vec![0; MAX_LOOP_PERIOD + 1],
        }
    }

    /// Repeats required at `period` to declare a loop (the Python's
    /// `_threshold`).
    ///
    /// `limit - period` is the repeat count that makes a window of `limit`
    /// chunks exactly periodic — the condition the original full-window scan
    /// raised on. For a period at or above the limit that arithmetic goes to
    /// zero or negative, which would fire on a single repeat; floor it at
    /// [`MIN_LOOP_REPEATS`] instead.
    ///
    /// The floor is the difference between "this lag repeated" and "this lag
    /// repeated enough to be a loop". At 1, a configuration like
    /// `stream_loop_limit: 33` fired on TWO chunks that merely happened to
    /// coincide 32 apart — ordinary prose reusing a sentence does that, and
    /// the healthy stream was aborted mid-answer. Dormant at the shipped
    /// limit of 100 (every period ≤ 32 needs 68+ repeats there), but the knob
    /// is documented as deciding *how many repeats* are required, and a
    /// smaller one silently converted it into "a coincidence is enough"
    /// (AUDIT #481).
    pub fn threshold(&self, period: i64) -> i64 {
        MIN_LOOP_REPEATS.max(self.limit - period)
    }

    /// Record one generated chunk; return `true` when a loop is detected.
    ///
    /// Chunk-type-agnostic by design: the gateway feeds both visible text and
    /// reasoning text, because a model can run away inside its thinking trace
    /// where a text-only detector sees nothing (AUDIT #280). An empty chunk
    /// is ignored — it carries no evidence either way, and counting it as a
    /// repetition would let a provider's empty keep-alive frames trip the
    /// detector.
    pub fn feed(&mut self, text: &str) -> bool {
        if self.max_period == 0 || text.is_empty() {
            return false;
        }
        let n = self.recent.len();
        let top = n.min(self.max_period);
        let mut looping = false;
        for p in 1..=top {
            if self.recent[n - p] == text {
                self.runs[p] += 1;
            } else {
                self.runs[p] = 0;
            }
            if self.runs[p] >= self.threshold(p as i64) {
                looping = true;
            }
        }
        self.recent.push_back(text.to_string());
        if self.recent.len() > self.max_period {
            self.recent.pop_front();
        }
        looping
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // -- TestLoopDetector (test_fix_round10) --------------------------------

    #[test]
    fn detects_period_one_stutter() {
        let mut det = LoopDetector::new(10);
        let mut fired_at = None;
        for i in 0..30 {
            if det.feed("same") {
                fired_at = Some(i);
                break;
            }
        }
        // A run of `limit` identical chunks is exactly the old threshold.
        assert_eq!(fired_at, Some(9));
    }

    #[test]
    fn detects_short_periods() {
        // Periodic output of period <= MAX_LOOP_PERIOD must still abort.
        for period in 2..=(MAX_LOOP_PERIOD as i64) {
            let mut det = LoopDetector::new(30);
            let mut fired_at = None;
            for i in 0..300 {
                if det.feed(&format!("c{}", i % period)) {
                    fired_at = Some(i);
                    break;
                }
            }
            assert!(fired_at.is_some(), "period {period} not detected");
        }
    }

    #[test]
    fn healthy_stream_never_fires() {
        let mut det = LoopDetector::new(100);
        for i in 0..5000 {
            assert!(!det.feed(&format!("token-{i}")), "false positive at {i}");
        }
    }

    #[test]
    fn disabled_when_limit_is_zero() {
        let mut det = LoopDetector::new(0);
        for _ in 0..500 {
            assert!(!det.feed("same"));
        }
    }

    #[test]
    fn disabled_when_limit_is_negative() {
        let mut det = LoopDetector::new(-1);
        for _ in 0..500 {
            assert!(!det.feed("same"));
        }
    }

    #[test]
    fn small_limits_are_safe() {
        // limit=1..3 must not panic or fire spuriously (old deque maxlen bug).
        for limit in [1, 2, 3] {
            let mut det = LoopDetector::new(limit);
            assert!(!det.feed("a"));
            assert!(!det.feed("a"));
        }
    }

    // -- AUDIT #481 (test_fix_round158) ---------------------------------------

    #[test]
    fn one_coincidental_match_is_not_a_loop() {
        // Two chunks that merely coincide `limit - 1` apart are ordinary
        // prose. At `stream_loop_limit: 33` the arithmetic floor went to 1
        // for period 32, so a single matching lag — a sentence reused 32
        // chunks later — aborted the stream mid-answer.
        let mut det = LoopDetector::new(33);
        for i in 0..33 {
            assert!(!det.feed(&format!("c{i}")));
        }
        assert!(!det.feed("c1"), "one coincidental match is not a loop");
    }

    #[test]
    fn the_floor_is_three_at_any_period() {
        // The knob decides *how many repeats* are required, so the floor is
        // the smallest count that is evidence of a loop rather than a
        // coincidence.
        let det = LoopDetector::new(33);
        assert_eq!(det.threshold(32), MIN_LOOP_REPEATS);
        assert_eq!(det.threshold(1), 32);
        // Dormant at the shipped limit: every period <= MAX_LOOP_PERIOD
        // needs >= 68.
        let det = LoopDetector::new(100);
        assert_eq!(det.threshold(32), 68);
    }

    #[test]
    fn a_real_loop_still_fires_at_a_small_limit() {
        // The floor must not disarm the detector where it is meant to fire.
        let mut det = LoopDetector::new(10);
        let mut fires = Vec::new();
        for _ in 0..12 {
            fires.push(det.feed("same"));
        }
        assert!(fires[9], "{fires:?}");
        assert!(!fires[..9].iter().any(|f| *f), "{fires:?}");
    }

    #[test]
    fn genuine_short_period_loop_still_fires() {
        // A 3-chunk cycle repeated to the threshold is caught.
        let mut det = LoopDetector::new(10);
        let mut fires = Vec::new();
        fires.push(det.feed("a"));
        fires.push(det.feed("b"));
        fires.push(det.feed("c"));
        for _ in 0..12 {
            fires.push(det.feed("a"));
            fires.push(det.feed("b"));
            fires.push(det.feed("c"));
        }
        assert!(
            fires.into_iter().any(|f| f),
            "a repeating cycle at period 3 must still be detected"
        );
    }
}
