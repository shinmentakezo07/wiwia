//! wiwi-config — port of `wiwi/config.py`.
//!
//! Config loading: `wiwi.yaml` → typed models, `os.environ/NAME`
//! interpolation, `.env` loading, fail-fast validation.
//!
//! Pipeline (`loader::load_config`):
//! 1. read the file (every I/O failure folds into [`ConfigError`], the one
//!    error type the CLI knows how to report — AUDIT #392);
//! 2. parse YAML and require a top-level mapping;
//! 3. [`interpolate::interpolate`] resolves `os.environ/NAME` references
//!    (missing → `""`);
//! 4. the empty-key provider filter drops providers whose keys all
//!    resolved to `""`, logging each drop with its env var names
//!    (AUDIT #182), and the model entries that referenced them;
//! 5. deserialize into [`WiwiConfig`] and run every field/model validator
//!    via [`WiwiConfig::validate`].
//!
//! Porting notes:
//! * Pydantic `field_validator` → `validate()` methods called by
//!   `WiwiConfig::validate` after deserialization; errors carry the
//!   Pydantic-style `invalid config at '<loc>': <msg>` location.
//! * `model_validator(mode="after")` → the same pass (the mutating ones
//!   normalize in place).
//! * `Literal[PROVIDER_TYPES]` → the [`ProviderType`] enum;
//!   [`PROVIDER_TYPES`] stays the single source of truth.
//! * Defaults match the Python defaults exactly — every defaulted struct
//!   has a manual `Default` impl (the derive would give 0/""/false).

pub mod error;
pub mod interpolate;
pub mod loader;
pub mod models;

pub use error::ConfigError;
pub use interpolate::{load_env, split_env_list};
pub use loader::{load_config, load_config_from_string};
pub use models::*;
