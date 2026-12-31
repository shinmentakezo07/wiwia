//! HTTP routers, one module per surface (the port of
//! `wiwi/server/routers/`).

pub mod admin;
pub mod auth;
mod common;
pub mod oauth;
pub mod public;
pub mod realtime;
pub mod system;
pub mod v1;
