//! Port of `wiwi/streaming/` — the delta taxonomy, SSE parsing/writing, the
//! stream state machine, incremental JSON, tool-args schema validation, text
//! coalescing, loop detection, and the resume/tape journal.

pub mod coalesce;
pub mod deltas;
pub mod loopdetect;
pub mod machine;
pub mod partial_json;
pub mod resume;
pub mod sse;
pub mod tape_store;
pub mod validation;

pub use coalesce::*;
pub use deltas::*;
pub use loopdetect::*;
pub use machine::*;
pub use partial_json::*;
pub use resume::*;
pub use sse::*;
pub use tape_store::*;
pub use validation::*;
