//! Aidash backend, implemented by Reinhardt applications.
// The Conductor settlement chain (`judge::settle_ready_items`) and nested remote
// command futures exceed rustc's default query depth of 128. The limit is
// compile-time bookkeeping only; prefer boxing a future at a module boundary
// before raising it again.
#![recursion_limit = "256"]
#![cfg_attr(test, allow(clippy::disallowed_methods))] // Unit-test fixtures reach the database outside a tenancy scope.
extern crate self as aidash_server;

// One file serves the unit tests and `aidash-server-test-support`, so a changed
// signature cannot leave one of them behind.
#[cfg(test)]
#[path = "../../crates/aidash-server-test-support/src/tenant_roots.rs"]
mod tenant_roots;

pub mod apps;
pub mod config;
pub mod error;
pub mod http;
/// Process telemetry: stderr logs and OTLP export (#1428).
pub(crate) mod telemetry;
pub use apps::execution::context;
pub use apps::execution::repositories::store;
pub use apps::execution::{activation, capabilities, generation};
pub use apps::execution::{bus, openrouter, provider, research, runtime as harness};
pub use apps::federation::remote::runtime as federation;
pub use apps::federation::transactions;
pub use apps::identity as authorization;
pub use apps::identity::oidc as dashboard_auth;
pub use apps::knowledge as semantic;
pub use apps::marketplace::services as marketplace;
pub use apps::operations as orchestration;
pub use apps::registry::{self, workbench};
pub use apps::registry::{knowledge, skill_import};
pub use apps::workspaces as collaboration;
pub use apps::workspaces::serializers::entities as domain;
pub use apps::workspaces::sse;
pub use config::settings::get_settings;
pub use config::urls::routes;
pub use error::{Error, Result};

pub use apps::execution::services::lifecycle;

pub use apps::execution::services::capabilities as tool;

pub(crate) mod api_schema;

pub mod bootstrap;

pub mod cache;

pub mod database;

#[cfg(feature = "test-support")]
#[doc(hidden)]
pub use apps::identity::services::remote::execution::commands::onward_model_regression;

#[cfg(test)]
#[path = "apps/execution/repositories/egress/tests.rs"]
mod egress_tests;
