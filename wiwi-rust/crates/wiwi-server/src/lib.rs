//! Port of `wiwi/server/` — the axum application: routes, schemas, services,
//! stores, and the app factory.
//!
//! DASHBOARD PARITY (binding): the admin SPA (web/) is NOT ported — it is
//! TypeScript and ships as built static assets under /admin. The Rust server
//! must (a) implement every route in `route_inventory` with the exact
//! request/response shapes the Python handlers produce, and (b) serve the
//! built SPA. `route_inventory::expected_routes()` is the checklist; the
//! integration test asserts the axum app's real route set equals it.

pub mod app;
pub mod backup;
pub mod errors;
pub mod healer;
pub mod metrics;
pub mod observability;
pub mod playground;
pub mod py;
pub mod route_inventory;
pub mod routers;
pub mod spa_static;
pub mod state;
pub mod stats;
pub mod validation;
