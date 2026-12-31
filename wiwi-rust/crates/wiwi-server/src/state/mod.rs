//! Server state: the port of `AppState` plus the admin persistence seams it
//! owns (`ConfigStore`, `ResponseStore`).
//!
//! Persistence is a condensed port of `wiwi/server/config_store.py`: the same
//! tables and the same "YAML first, DB rows layered over it" merge, with the
//! admin mutation surface the dashboard actually calls.

pub mod app_state;
pub mod config_store;
pub mod db;
pub mod response_store;
pub mod throttle;

pub use app_state::AppState;
pub use config_store::{ConfigStore, LimitPatch};
pub use db::{
    normalize_db_url, open_db, open_db_with_pool, pg_options, provider_key_from_row, provider_view,
    row_exists,
};
pub use response_store::{ResponseStore, StoredResponse};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicI64};
use std::sync::Arc;
use std::time::Instant;
pub use throttle::{AttemptThrottle, PgBearerCache};

use serde_json::{json, Map, Value};
use sqlx::Row;
use tokio::sync::RwLock;

use wiwi_auth::{AuthService, UserService};
use wiwi_auth::{Db, SqlVal};
use wiwi_config::models::WiwiConfig;
use wiwi_core::gateway::{Gateway, HttpPoolLimits, SharedCostEngine};
use wiwi_logging::db_sink::{DBSink, LogDb};
use wiwi_logging::subsystem::LoggingSubsystem;
use wiwi_ratelimit::Limiter;
use wiwi_router::key::{ProviderAccount, ProviderKey};
use wiwi_router::Router;
