//! Port of `wiwi/streaming/coalesce.py` — merge consecutive TextDeltas under
//! backpressure.
//!
//! When the client is slow to consume, the queue fills up and the pump blocks.
//! Instead of sending thousands of micro-frames, the coalescer merges
//! consecutive `TextDelta`s into fewer, larger chunks — reducing SSE frame
//! overhead and client-side parse work.
//!
//! It activates only when queue depth exceeds a threshold; for fast consumers,
//! the coalescer is a no-op (single delta passes through immediately).
//!
//! Never coalesces across `ToolCallOpen/Close`, `ServerToolResultDelta`,
//! `ThinkingDelta`, `UsageFinal`, `Finish`, `StreamEnd`, or `StreamError` —
//! these are control deltas whose ordering contract must be preserved.

use std::time::Instant;

use crate::deltas::{IRStreamDelta, TextDelta};

/// Port of `DeltaCoalescer` — merge consecutive TextDeltas when queue depth
/// is high.
///
/// Call [`feed`](Self::feed) for each delta. When the queue depth is below
/// the threshold, deltas pass through immediately. When above, consecutive
/// TextDeltas are buffered and flushed when:
/// - a non-mergeable delta arrives,
/// - the buffer exceeds `max_bytes`,
/// - or `max_ms` has elapsed since the first buffered delta.
#[derive(Debug)]
pub struct DeltaCoalescer {
    max_bytes: usize,
    max_ms: f64,
    threshold: usize,
    buf: Vec<String>,
    buf_bytes: usize,
    /// `None` mirrors the Python `0.0` sentinel: nothing buffered, no
    /// deadline running.
    buf_start: Option<Instant>,
}

impl Default for DeltaCoalescer {
    fn default() -> Self {
        Self::new(8192, 50.0, 100)
    }
}

impl DeltaCoalescer {
    pub fn new(max_bytes: usize, max_ms: f64, threshold: usize) -> Self {
        DeltaCoalescer {
            max_bytes,
            max_ms,
            threshold,
            buf: Vec::new(),
            buf_bytes: 0,
            buf_start: None,
        }
    }

    /// Process `delta` and return the list of deltas to emit.
    ///
    /// `queue_depth` is the current depth of the output queue. When below
    /// `threshold`, all buffering is bypassed for zero-overhead passthrough.
    pub fn feed(&mut self, delta: IRStreamDelta, queue_depth: usize) -> Vec<IRStreamDelta> {
        if queue_depth < self.threshold {
            // Fast path: flush any pending buffer, then pass through.
            let mut out = self.flush();
            out.push(delta);
            return out;
        }

        if let IRStreamDelta::TextDelta(t) = &delta {
            // Buffer the text for coalescing.
            if self.buf.is_empty() {
                self.buf_start = Some(Instant::now());
            }
            // Python increments `_buf_bytes` by `len(delta.text)` — the
            // Unicode character count, despite the field's name — not UTF-8
            // byte length.
            self.buf_bytes += t.text.chars().count();
            self.buf.push(t.text.clone());
            // Check flush conditions.
            let deadline_due = self
                .buf_start
                .map(|s| Instant::now().duration_since(s).as_secs_f64() * 1000.0 >= self.max_ms)
                .unwrap_or(false);
            if self.buf_bytes >= self.max_bytes || deadline_due {
                return self.flush();
            }
            Vec::new()
        } else {
            // Non-mergeable: flush buffer, then pass through.
            let mut out = self.flush();
            out.push(delta);
            out
        }
    }

    fn flush(&mut self) -> Vec<IRStreamDelta> {
        if self.buf.is_empty() {
            return Vec::new();
        }
        let merged = TextDelta {
            text: self.buf.concat(),
        };
        self.buf.clear();
        self.buf_bytes = 0;
        self.buf_start = None;
        vec![IRStreamDelta::TextDelta(merged)]
    }

    /// Flush the buffer when its `max_ms` deadline has passed.
    ///
    /// `feed()` only evaluates the deadline when the *next* delta arrives, so
    /// a consumer that stops receiving upstream data held the buffer with no
    /// timer: `max_ms` acted as a maximum lag only for a delta-tight stream
    /// and as an unbounded lag whenever the upstream went quiet (AUDIT #277).
    /// Callers on the consumer side poll this so the deadline is honoured
    /// against the wall clock rather than against upstream traffic, then
    /// continue with `feed` for the delta already in hand.
    pub fn flush_due(&mut self, now: Option<Instant>) -> Vec<IRStreamDelta> {
        let Some(start) = self.buf_start else {
            return Vec::new();
        };
        let now = now.unwrap_or_else(Instant::now);
        if now.duration_since(start).as_secs_f64() * 1000.0 >= self.max_ms {
            return self.flush();
        }
        Vec::new()
    }

    /// Seconds the oldest buffered text has been held; 0.0 when empty.
    pub fn buffered_s(&self) -> f64 {
        match self.buf_start {
            Some(start) => Instant::now().duration_since(start).as_secs_f64(),
            None => 0.0,
        }
    }

    /// Flush any remaining buffered deltas.
    pub fn drain(&mut self) -> Vec<IRStreamDelta> {
        self.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deltas::ToolCallOpen;

    fn text(s: &str) -> IRStreamDelta {
        IRStreamDelta::TextDelta(TextDelta { text: s.into() })
    }

    // -- TestDeltaCoalescer (test_streaming_improvements.py) ----------------

    #[test]
    fn passthrough_under_threshold() {
        // When queue depth is low, deltas pass through immediately.
        let mut c = DeltaCoalescer::new(8192, 50.0, 100);
        let d = text("hello");
        let result = c.feed(d, 10);
        assert_eq!(result.len(), 1);
        assert!(matches!(&result[0], IRStreamDelta::TextDelta(t) if t.text == "hello"));
    }

    #[test]
    fn coalesce_above_threshold() {
        // When queue depth is high, TextDeltas are buffered.
        let mut c = DeltaCoalescer::new(1000, 1000.0, 10);
        let r1 = c.feed(text("hello "), 20);
        assert!(r1.is_empty()); // buffered
        let r2 = c.feed(text("world"), 20);
        assert!(r2.is_empty()); // still buffered (below max_bytes/max_ms)
        let drained = c.drain();
        assert_eq!(drained.len(), 1);
        assert!(matches!(&drained[0], IRStreamDelta::TextDelta(t) if t.text == "hello world"));
    }

    #[test]
    fn flush_on_max_bytes() {
        let mut c = DeltaCoalescer::new(10, 1000.0, 10);
        c.feed(text("12345"), 20);
        let result = c.feed(text("67890"), 20);
        assert_eq!(result.len(), 1);
        assert!(matches!(&result[0], IRStreamDelta::TextDelta(t) if t.text == "1234567890"));
    }

    #[test]
    fn flush_on_non_mergeable() {
        let mut c = DeltaCoalescer::new(1000, 1000.0, 10);
        c.feed(text("hello "), 20);
        let result = c.feed(IRStreamDelta::StreamEnd, 20);
        assert_eq!(result.len(), 2);
        assert!(matches!(&result[0], IRStreamDelta::TextDelta(t) if t.text == "hello "));
        assert!(matches!(result[1], IRStreamDelta::StreamEnd));
    }

    #[test]
    fn never_coalesce_control_deltas() {
        let mut c = DeltaCoalescer::new(1000, 1000.0, 10);
        let d = IRStreamDelta::ToolCallOpen(ToolCallOpen {
            index: 0,
            id: "call_1".into(),
            name: "search".into(),
            builtin: None,
            block_type: Default::default(),
        });
        let result = c.feed(d, 20);
        assert_eq!(result.len(), 1);
        assert!(matches!(result[0], IRStreamDelta::ToolCallOpen(_)));
    }

    #[test]
    fn drain_empty() {
        let mut c = DeltaCoalescer::default();
        assert!(c.drain().is_empty());
    }

    // -- the wall-clock deadline (test_fix_round92) --------------------------

    #[test]
    fn flush_due_releases_text_after_the_deadline_with_no_new_delta() {
        // The regression: 200 ms of silence held the buffer indefinitely
        // (AUDIT #277).
        let mut c = DeltaCoalescer::new(8192, 50.0, 100);
        c.feed(text("hello "), 4096);
        c.feed(text("world"), 4096);

        // Nothing has expired yet.
        assert!(c.flush_due(Some(Instant::now())).is_empty());

        // Past the deadline, and without any further feed() call.
        let out = c.flush_due(Some(Instant::now() + std::time::Duration::from_secs(1)));
        let merged: String = out
            .iter()
            .filter_map(|d| match d {
                IRStreamDelta::TextDelta(t) => Some(t.text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(merged, "hello world");
        // Idempotent: the buffer is drained.
        assert!(c
            .flush_due(Some(Instant::now() + std::time::Duration::from_secs(2)))
            .is_empty());
    }

    #[test]
    fn buffered_s_tracks_the_oldest_held_text() {
        let mut c = DeltaCoalescer::new(8192, 50.0, 100);
        assert_eq!(c.buffered_s(), 0.0);
        c.feed(text("x"), 4096);
        assert!(c.buffered_s() >= 0.0);
        c.drain();
        assert_eq!(c.buffered_s(), 0.0);
    }

    #[test]
    fn flush_due_is_silent_on_an_empty_buffer() {
        let mut c = DeltaCoalescer::default();
        assert!(c
            .flush_due(Some(Instant::now() + std::time::Duration::from_secs(10)))
            .is_empty());
    }

    #[test]
    fn fast_consumer_still_bypasses_buffering() {
        // Below the threshold, even TextDeltas pass through unmerged and any
        // pending buffer is flushed in front of them.
        let mut c = DeltaCoalescer::new(8192, 50.0, 10);
        c.feed(text("a"), 4096); // buffered
        let out = c.feed(text("b"), 1); // fast consumer
        assert_eq!(out.len(), 2);
        assert!(matches!(&out[0], IRStreamDelta::TextDelta(t) if t.text == "a"));
        assert!(matches!(&out[1], IRStreamDelta::TextDelta(t) if t.text == "b"));
    }

    #[test]
    fn max_bytes_counts_characters_like_python_len() {
        // Python coalesce.py increments `_buf_bytes` by `len(delta.text)`
        // (Unicode character count): 5 x "é" is 5 < 8 in Python even though
        // it is 10 UTF-8 bytes; 5 + 3 = 8 reaches the threshold.
        let mut c = DeltaCoalescer::new(8, 1e9, 10);
        assert!(c.feed(text("ééééé"), 20).is_empty());
        let out = c.feed(text("ééé"), 20);
        assert_eq!(out.len(), 1);
        assert!(matches!(&out[0], IRStreamDelta::TextDelta(t) if t.text == "éééééééé"));
    }
}
