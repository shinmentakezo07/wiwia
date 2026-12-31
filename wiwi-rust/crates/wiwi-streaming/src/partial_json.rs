//! Port of `wiwi/streaming/partial_json.py` — incremental JSON parser for
//! streaming tool-call arguments.
//!
//! Parses **incomplete** JSON streams so clients can render tool arguments
//! as they arrive, and **auto-repairs truncated JSON** at close time
//! (append missing `"`, `]`, `}`) instead of dropping args to `{}`. Never
//! raises on malformed or truncated input; returns the best-effort value
//! (`{}` as ultimate fallback).
//!
//! The implementation is split across focused submodules under
//! `partial_json/`; this module is the facade that re-exports the public
//! surface, so `wiwi_streaming::partial_json::*` paths are unchanged.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde_json::Value;

use crate::sse::py_isspace;

mod heal;
mod parser;
mod repair;
mod scan;
mod stats;
mod trim;

pub use parser::{parse_partial, parse_repaired_json, repair_to_object, PartialJSONParser};
pub use repair::repair_truncated_json;
pub use scan::{scan_json, ScanState, Scanned, MAX_BUFFER_BYTES, MAX_REPAIR_DEPTH};
pub use stats::{heal_stats, reset_heal_stats};

#[cfg(test)]
use heal::{heal_json_text, heal_json_text_with_limit};
#[cfg(test)]
use scan::{from_json_str, MAX_JSON_DEPTH};
#[cfg(test)]
use stats::HealStatsRecorder;

#[cfg(test)]
mod tests;
