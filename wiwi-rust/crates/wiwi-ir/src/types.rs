//! Port of `wiwi/ir/types.py` — canonical IR types.
//!
//! Split into focused submodules (content blocks, generation params, and
//! request/response shapes) with everything re-exported here, so
//! `wiwi_ir::types::*` keeps the flat module surface the Python module has.

mod content;
mod params;
mod request;
#[cfg(test)]
mod tests;

pub use content::*;
pub use params::*;
pub use request::*;
