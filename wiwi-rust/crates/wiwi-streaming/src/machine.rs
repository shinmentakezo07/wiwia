//! Port of `wiwi/streaming/machine.py` — the delta-stream state machine,
//! made explicit and checkable.
//!
//! START --StreamStart--> BODY --content / Open/Args/Close--> BODY
//!                        BODY --Finish--> FINISHED --StreamEnd--> DONE
//!    any --StreamError--> FAILED                            (terminal)
//!
//! The machine is a pure observer: `observe` returns a problem or None and
//! never raises, so wiring it into a hot path cannot break a response.
//! Siblings and repeated usage are legal, per the contract.

use std::collections::HashSet;

use crate::deltas::IRStreamDelta;

/// The phases of a single response stream. BODY is the only phase that
/// accepts content, tool lifecycle and usage deltas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Phase {
    #[default]
    Start,
    Body,
    Finished,
    Done,
    Failed,
}

impl Phase {
    pub fn as_str(&self) -> &'static str {
        match self {
            Phase::Start => "START",
            Phase::Body => "BODY",
            Phase::Finished => "FINISHED",
            Phase::Done => "DONE",
            Phase::Failed => "FAILED",
        }
    }
}

/// Port of `DeltaStreamState` — tracks one stream's phase and reports the
/// first contract violation.
///
/// ```ignore
/// let mut state = DeltaStreamState::new();
/// for d in deltas {
///     if let Some(problem) = state.observe(&d) { /* log / count */ }
/// }
/// ```
#[derive(Debug, Default)]
pub struct DeltaStreamState {
    pub phase: Phase,
    /// Tool indices currently open. Several may be open at once (parallel
    /// siblings) and they may close in ANY order.
    pub open_tools: HashSet<i64>,
    pub saw_usage: bool,
    /// The first violation seen, kept so a test can assert after the fact.
    pub problem: Option<String>,
}

impl DeltaStreamState {
    pub fn new() -> Self {
        Self::default()
    }

    /// True once the stream can produce nothing further.
    pub fn terminal(&self) -> bool {
        matches!(self.phase, Phase::Done | Phase::Failed)
    }

    /// Advance the machine by one delta; return a problem, or None. Never
    /// raises. A stream that has already reported a violation keeps its
    /// first problem — the useful question is always "what went wrong
    /// first".
    pub fn observe(&mut self, d: &IRStreamDelta) -> Option<String> {
        if self.problem.is_some() {
            return None;
        }
        let problem = self.advance(d);
        if problem.is_some() {
            self.problem = problem.clone();
        }
        problem
    }

    fn advance(&mut self, d: &IRStreamDelta) -> Option<String> {
        // A terminal phase accepts nothing further — not even a second
        // StreamError or a StreamError after StreamEnd. The contract says
        // "exactly one of StreamEnd | StreamError", and "may terminate at any
        // point" means any point BEFORE that one terminal, not after it.
        if self.terminal() {
            return Some(format!(
                "{} after the stream already ended (phase={})",
                d.type_name(),
                self.phase.as_str()
            ));
        }
        // StreamError is the one delta legal from any non-terminal phase,
        // including after a Finish: it is the abnormal terminal and replaces
        // everything after the last emitted delta.
        if let IRStreamDelta::StreamError(_) = d {
            self.phase = Phase::Failed;
            self.open_tools.clear();
            return None;
        }
        if let IRStreamDelta::StreamStart(_) = d {
            if self.phase == Phase::Body {
                return Some("StreamStart repeated (the contract allows exactly one)".to_string());
            }
            if self.phase != Phase::Start {
                return Some(format!(
                    "StreamStart after the stream ended (phase={})",
                    self.phase.as_str()
                ));
            }
            self.phase = Phase::Body;
            return None;
        }
        if self.phase == Phase::Start {
            return Some(format!("{} before StreamStart", d.type_name()));
        }
        match d {
            IRStreamDelta::ToolCallOpen(t) => {
                if self.open_tools.contains(&t.index) {
                    return Some(format!("ToolCallOpen re-opened tool index {}", t.index));
                }
                self.open_tools.insert(t.index);
                None
            }
            IRStreamDelta::ToolCallArgsDelta(t) => {
                if !self.open_tools.contains(&t.index) {
                    return Some(format!(
                        "ToolCallArgsDelta for closed tool index {}",
                        t.index
                    ));
                }
                None
            }
            IRStreamDelta::ToolCallClose(t) => {
                if !self.open_tools.contains(&t.index) {
                    return Some(format!("ToolCallClose for closed tool index {}", t.index));
                }
                self.open_tools.remove(&t.index);
                None
            }
            IRStreamDelta::UsageFinal(_) => {
                // May repeat, and may precede the last content delta: the
                // contract says so explicitly, and every encoder buffers
                // last-write-wins.
                self.saw_usage = true;
                None
            }
            IRStreamDelta::Finish(_) => {
                if self.phase != Phase::Body {
                    return Some(format!("Finish in phase {}", self.phase.as_str()));
                }
                self.phase = Phase::Finished;
                // A Finish with calls still open is legal: adapters finish
                // the turn and the encoder closes the group.
                None
            }
            IRStreamDelta::StreamEnd => {
                if self.phase != Phase::Finished {
                    return Some(format!(
                        "StreamEnd without Finish (phase={})",
                        self.phase.as_str()
                    ));
                }
                self.phase = Phase::Done;
                None
            }
            // Content and any other body delta. Legal in BODY, and also
            // after a Finish — UsageFinal "may precede the last content
            // delta", so a late content delta must not be reported as a
            // violation.
            _ => None,
        }
    }

    /// A one-line summary, for a log line or a test failure message.
    pub fn explain(&self) -> String {
        if let Some(problem) = &self.problem {
            return format!("INVALID phase={} problem={}", self.phase.as_str(), problem);
        }
        let mut s = format!("{} usage={}", self.phase.as_str(), self.saw_usage);
        if !self.open_tools.is_empty() {
            let mut tools: Vec<_> = self.open_tools.iter().copied().collect();
            tools.sort_unstable();
            s.push_str(&format!(" open_tools={:?}", tools));
        }
        s
    }
}

/// Port of `validate_stream` — check a completed delta list; return the first
/// violation or None. The test-facing entry point: an adapter can be driven
/// with a recorded upstream response and asserted to produce a legal stream.
pub fn validate_stream(deltas: &[IRStreamDelta]) -> Option<String> {
    let mut state = DeltaStreamState::new();
    for d in deltas {
        state.observe(d);
    }
    if let Some(problem) = state.problem {
        return Some(problem);
    }
    // DONE (Finish then StreamEnd) and FAILED (StreamError) are both
    // complete. FAILED is the abnormal terminal and legitimately has no
    // StreamEnd, so it must not be reported as a truncation.
    if !state.terminal() {
        return Some(format!(
            "stream ended in phase {} (no StreamEnd)",
            state.phase.as_str()
        ));
    }
    None
}

/// Port of `explain_encoder` — one-line encoder state, shared by every
/// stream encoder. The encoders hold the same conceptual state — which block
/// or item is open, which tool calls are live, how much prose is deferred
/// waiting for them — under different private vocabularies; this gives
/// every encoder one stable summary that logs and tests can rely on.
pub fn explain_encoder(
    open_item: Option<&str>,
    open_tools: &[i64],
    deferred_items: usize,
    deferred_chars: usize,
    tool_calls: usize,
    usage: bool,
) -> String {
    let mut parts = vec![
        format!("open={}", open_item.unwrap_or("none")),
        format!("tool_calls={}", tool_calls),
    ];
    let mut open_list = open_tools.to_vec();
    open_list.sort_unstable();
    if !open_list.is_empty() {
        parts.push(format!("open_tools={:?}", open_list));
    }
    if deferred_items > 0 {
        parts.push(format!(
            "deferred={}item/{}ch",
            deferred_items, deferred_chars
        ));
    }
    parts.push(format!("usage={}", if usage { "buffered" } else { "none" }));
    parts.join(" ")
}

#[cfg(test)]
mod tests;
