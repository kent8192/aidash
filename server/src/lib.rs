//! Aidash Workspace server and worker.
#![recursion_limit = "512"]
#![cfg_attr(test, allow(clippy::disallowed_methods))]
extern crate self as aidash_server;
mod acp;
pub mod bootstrap;
pub mod config;
// The W1D transaction infrastructure also provides capabilities to other builds.
mod api_schema;
#[allow(dead_code, unused_imports, unused_macros)]
pub mod database;
pub mod egress;
pub mod error;
pub mod execution_pods;
pub mod http;
pub mod identity;
pub mod inspection;
pub(crate) mod internal;
pub mod mcp;
pub mod models;
mod preview;
pub mod registry;
pub mod resources;
pub mod scaling;
pub mod store;
pub mod tasks;
mod tasks_db;
pub mod telemetry;
#[cfg(test)]
mod testing;
pub mod worker;
pub use error::{Error, Result};
pub use store::{Store, lock_workspace, tenants::lock_tenant};
