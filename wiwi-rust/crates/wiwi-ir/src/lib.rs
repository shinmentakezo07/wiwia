//! wiwi-ir — the canonical Internal Representation (IR).
//!
//! Port of `wiwi/ir/` (types.py, builtin_tools.py, translation.py).
//!
//! Every wire dialect (OpenAI Chat, OpenAI Responses, Anthropic Messages)
//! decodes into these types; every provider adapter encodes from them.
//! See docs/CORE.md and docs/ARCHITECTURE.md §4.2.
//!
//! Porting notes:
//! * `serde_json::Value` stands in for Python's `Any` where the Python is
//!   deliberately dynamic (tool args, extras, passthrough blocks).
//! * `CacheControl` (`dict | None`) is `Option<serde_json::Map<String, Value>>`.
//! * Python's `__post_init__` normalization is enforced by the type system
//!   here: `ToolUseBlockType` is an enum so a junk spelling cannot exist, and
//!   ids are `String` so wire decoders coerce at the boundary instead.

pub mod builtin_tools;
pub mod translation;
pub mod types;

pub use builtin_tools::*;
pub use translation::*;
pub use types::*;
