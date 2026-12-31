//! Port of `wiwi/router/` — model groups of deployments, provider key pools
//! with smooth weighted round-robin, cooldowns, retries and fallbacks.

pub mod alias;
pub mod catalog;
pub mod clock;
pub mod deployment;
pub mod key;
pub mod retries;
pub mod router;
pub mod wrr;

pub use clock::{monotonic, sleep_seconds};
pub use deployment::{percentile_sorted, DepEvent, DepWindow, Deployment};
pub use key::{FailoverMode, PickedKey, ProviderAccount, ProviderKey, KEY_STATUSES};
pub use retries::{
    deployment_scoped_failure, entitlement_refusal, execute_with_retries, retry_backoff, CallOne,
};
pub use router::{
    builtin_provider_types, default_base_url, deployment_from_params, failover_mode_of,
    provider_account_from_def, CrossProviderWRR, Router,
};
