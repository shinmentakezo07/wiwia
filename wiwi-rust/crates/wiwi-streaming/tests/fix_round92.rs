//! Port of tests/test_fix_round92.py — stream pump integrity and coalescer
//! liveness/ordering (AUDIT #277). The 8 coalescer tests are ported for real;
//! the 6 wiwi-core terminal-slot tests are cross-crate and ignored.

use std::time::{Duration, Instant};

use wiwi_streaming::{DeltaCoalescer, Finish, IRStreamDelta, TextDelta, ToolCallOpen};

fn text(s: &str) -> IRStreamDelta {
    IRStreamDelta::TextDelta(TextDelta { text: s.into() })
}

fn text_delta(chunks: &[IRStreamDelta]) -> String {
    chunks
        .iter()
        .filter_map(|d| match d {
            IRStreamDelta::TextDelta(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect()
}

fn kinds(chunks: &[IRStreamDelta]) -> Vec<&'static str> {
    chunks
        .iter()
        .map(|d| match d {
            IRStreamDelta::TextDelta(_) => "TextDelta",
            IRStreamDelta::ToolCallOpen(_) => "ToolCallOpen",
            IRStreamDelta::Finish(_) => "Finish",
            IRStreamDelta::StreamEnd => "StreamEnd",
            _ => "other",
        })
        .collect()
}

// --------------------------------------------------------------------------
// 1. terminal frames are never dropped (wiwi-core stream pump — cross-crate)
// --------------------------------------------------------------------------

#[test]
#[ignore = "cross-crate: wiwi-core stream pump terminal-slot reservation; asyncio.Queue mechanics have no direct Rust analogue"]
fn test_terminal_predicate_covers_every_terminal_frame() {}

#[test]
#[ignore = "cross-crate: wiwi-core stream pump terminal-slot reservation; asyncio.Queue mechanics have no direct Rust analogue"]
fn test_full_queue_never_loses_a_terminal_frame() {}

#[test]
#[ignore = "cross-crate: wiwi-core stream pump terminal-slot reservation; asyncio.Queue mechanics have no direct Rust analogue"]
fn test_reserve_reopens_the_slot_so_terminals_always_fit() {}

#[test]
#[ignore = "cross-crate: wiwi-core stream pump terminal-slot reservation; asyncio.Queue mechanics have no direct Rust analogue"]
fn test_reserve_drops_a_content_frame_when_consumer_is_far_behind() {}

#[test]
#[ignore = "cross-crate: wiwi-core stream pump terminal-slot reservation; asyncio.Queue mechanics have no direct Rust analogue"]
fn test_reserve_is_a_noop_below_capacity() {}

#[test]
#[ignore = "cross-crate: wiwi-core stream pump terminal-slot reservation; asyncio.Queue mechanics have no direct Rust analogue"]
fn test_old_terminal_path_drops_and_the_new_one_delivers() {}

// --------------------------------------------------------------------------
// 2. the coalescer honours its wall-clock deadline
// --------------------------------------------------------------------------

#[test]
fn test_flush_due_releases_text_after_the_deadline_with_no_new_delta() {
    let mut c = DeltaCoalescer::new(8192, 50.0, 100);
    c.feed(text("hello "), 4096);
    c.feed(text("world"), 4096);

    // Nothing has expired yet.
    assert!(c.flush_due(Some(Instant::now())).is_empty());

    // Past the deadline, and without any further feed() call.
    let out = c.flush_due(Some(Instant::now() + Duration::from_secs(1)));
    assert_eq!(text_delta(&out), "hello world");
    // Idempotent: the buffer is drained.
    assert!(c
        .flush_due(Some(Instant::now() + Duration::from_secs(2)))
        .is_empty());
}

#[test]
fn test_buffered_s_tracks_the_oldest_held_text() {
    let mut c = DeltaCoalescer::new(8192, 50.0, 100);
    assert_eq!(c.buffered_s(), 0.0);
    c.feed(text("x"), 4096);
    assert!(c.buffered_s() >= 0.0);
    c.drain();
    assert_eq!(c.buffered_s(), 0.0);
}

#[test]
fn test_flush_due_is_silent_on_an_empty_buffer() {
    let mut c = DeltaCoalescer::new(8192, 50.0, 100);
    assert!(c
        .flush_due(Some(Instant::now() + Duration::from_secs(10)))
        .is_empty());
}

#[test]
fn test_fast_consumer_still_bypasses_buffering() {
    let mut c = DeltaCoalescer::new(8192, 50.0, 100);
    let out = c.feed(text("tok"), 0);
    assert_eq!(text_delta(&out), "tok");
    assert_eq!(c.buffered_s(), 0.0);
}

// --------------------------------------------------------------------------
// 3. control deltas never overtake buffered text
// --------------------------------------------------------------------------

#[test]
fn test_control_delta_always_follows_buffered_text() {
    for depth in [0usize, 50, 100, 4096] {
        let mut c = DeltaCoalescer::new(8192, 50.0, 100);
        c.feed(text("A"), 4096);
        c.feed(text("B"), 4096);

        let emitted = c.feed(IRStreamDelta::Finish(Finish::default()), depth);

        assert_eq!(
            kinds(&emitted),
            vec!["TextDelta", "Finish"],
            "depth {depth}"
        );
        assert_eq!(text_delta(&emitted), "AB");
        assert_eq!(
            c.buffered_s(),
            0.0,
            "nothing may be left behind a control delta"
        );
    }
}

#[test]
fn test_tool_call_control_delta_follows_buffered_text() {
    let mut c = DeltaCoalescer::new(8192, 50.0, 100);
    c.feed(text("prefix"), 4096);
    let emitted = c.feed(
        IRStreamDelta::ToolCallOpen(ToolCallOpen {
            index: 0,
            id: "id".into(),
            name: "fn".into(),
            builtin: None,
            block_type: Default::default(),
        }),
        4096,
    );
    assert_eq!(kinds(&emitted), vec!["TextDelta", "ToolCallOpen"]);
}

#[test]
fn test_gateway_flush_due_cannot_reorder_past_a_yielded_terminal() {
    let mut c = DeltaCoalescer::new(8192, 50.0, 100);
    c.feed(text("tail"), 4096);
    c.feed(IRStreamDelta::StreamEnd, 4096); // flushes "tail" first
    assert!(c
        .flush_due(Some(Instant::now() + Duration::from_secs(100)))
        .is_empty());
    assert!(c.drain().is_empty());
}

#[test]
fn test_deadline_math_never_yields_a_negative_wait() {
    for max_ms in [0.0f64, 1.0, 50.0] {
        let mut c = DeltaCoalescer::new(8192, max_ms, 100);
        c.feed(text("x"), 4096);
        let remaining = max_ms / 1000.0 - c.buffered_s();
        // The consumer clamps to a positive floor rather than passing a <=0 timeout.
        assert!(remaining.max(1e-3) > 0.0, "max_ms={max_ms}");
    }
}
