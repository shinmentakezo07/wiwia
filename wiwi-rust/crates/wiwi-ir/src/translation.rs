//! Port of `wiwi/ir/translation.py` — shared canonical translation helpers.
//!
//! These live in `wiwi-ir` — not in `wiwi-wire` — because both the inbound
//! codecs and the outbound adapters need the same mappings, and the layering
//! rule forbids `wiwi-providers` from importing anything in `wiwi-wire`.
//! `wiwi-ir` is the one crate both layers may import from, so the shared
//! vocabulary lives here and the two sides cannot drift apart.
//!
//! Split into focused submodules (finish reasons, extras, coercions and typed
//! passthrough, usage arithmetic) with everything re-exported here, so
//! `wiwi_ir::translation::*` keeps the flat module surface the Python module
//! has.

mod coerce;
mod extras;
mod finish;
#[cfg(test)]
mod tests;
mod usage;

pub use coerce::*;
pub use extras::*;
pub use finish::*;
pub use usage::*;
