//! Aidash backend, implemented by Reinhardt applications.
#![cfg_attr(test, allow(clippy::disallowed_methods))] // Unit-test fixtures reach the database outside a tenancy scope.
extern crate self as aidash_server;

#[cfg(test)]
#[path = "apps/execution/tests/support/tenant_roots.rs"]
mod tenant_roots;

pub mod apps;
pub mod config;
pub mod error;
pub mod http;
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

pub mod database;

#[cfg(test)]
#[path = "apps/execution/repositories/egress/tests.rs"]
mod egress_tests;

/// Verification-branch patch for #1428: report a repeating warning once per key,
/// then count repeats at debug level. Not the #1428 fix.
pub(crate) fn first_warning(key: String) -> bool {
	use std::collections::HashSet;
	use std::sync::{LazyLock, Mutex};
	static SEEN: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(|| Mutex::new(HashSet::new()));
	// Bounded: past 1,024 keys the set starts over, so memory stays flat and a
	// long-lived repeat is reported again at most once per cycle.
	const LIMIT: usize = 1024;
	SEEN.lock()
		.map(|mut seen| {
			if seen.len() >= LIMIT {
				seen.clear();
			}
			seen.insert(key)
		})
		.unwrap_or(true)
}
