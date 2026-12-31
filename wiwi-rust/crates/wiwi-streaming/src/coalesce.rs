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
mod tests;
