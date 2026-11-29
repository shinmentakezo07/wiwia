//! wiwi-logging — port of `wiwi/logging_core/`.
//!
//! Modules (one per Python file):
//! * [`events`] — `LogEvent` for the three streams (request / proxy / audit).
//!   Never mixed.
//! * [`hist`] — compact log-scale histograms for percentile rollups.
//! * [`stats`] — `VALID_METRICS` + `tps_sample_ratio`, defined locally (the
//!   Python lives in `wiwi.server.stats`; the Rust crate graph forbids this
//!   crate depending on wiwi-server, which depends on this crate).
//! * [`db_sink`] — the SQLAlchemy async DB sink ported to `sqlx` (SQLite
//!   pool; Postgres parity documented in the module).
//! * [`subsystem`] — the in-memory queues + background worker tasks + SSE
//!   fan-out plumbing (structlog → `tracing`, asyncio queues → tokio mpsc).
//! * [`retention`] — the periodic rollup+prune sweeper.

pub mod db_sink;
pub mod events;
pub mod hist;
pub mod retention;
pub mod stats;
pub mod subsystem;

pub use db_sink::*;
pub use events::*;
pub use hist::*;
pub use retention::*;
pub use stats::*;
pub use subsystem::*;
