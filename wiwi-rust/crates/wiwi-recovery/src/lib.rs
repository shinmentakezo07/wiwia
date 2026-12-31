//! Port of `wiwi/core/recovery.py` — shared recovery primitives: backoff,
//! circuit breakers, probe verdicts.
//!
//! Used by the router retry loop, the Hermes auto-refresh service, and
//! the HealthHealer. Contracts only — no dialect or provider branching.
//!
//! Porting note (crate-graph): in Python this module also imports
//! `providers.base`/`providers.registry` (for `build_url` and the
//! `HealthHealer`), while the provider adapters import `CircuitBreaker` from
//! here — a runtime-resolved cycle. In Rust the cycle is broken by layering:
//! this crate holds the pure primitives only; `build_url` and `HealthHealer`
//! (which need the adapter/registry seams) live in `wiwi-core`, where the
//! gateway — their other consumer — lives anyway.
//!
//! The crate is split across focused submodules (mirroring the sections of
//! the Python file); this module is the facade that re-exports the public
//! surface, so `wiwi_recovery::*` paths are unchanged.

pub mod backoff;
pub mod circuit_breaker;
pub mod clock;
pub mod probe;
pub mod retry_after;

pub use backoff::Backoff;
pub use circuit_breaker::CircuitBreaker;
pub use clock::wall_clock;
pub use probe::{
    body_is_error_envelope, probe_request, probe_verdict, ProbeVerdict, MODEL_BAD_DEAD_STREAK,
    PROBE_CONCURRENCY, PROBE_MAX_TOKENS,
};
pub use retry_after::parse_retry_after;
