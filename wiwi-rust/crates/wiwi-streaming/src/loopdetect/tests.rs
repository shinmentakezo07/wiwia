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
