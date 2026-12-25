//! Consolidated integration test binary for the `persistence` partition (ADR 0263).
#![recursion_limit = "256"]
#![allow(clippy::disallowed_methods, clippy::duplicate_mod)]

#[allow(unused_imports)]
pub use aidash_server_test_support::federation as peering;
#[allow(unused_imports)]
pub use aidash_server_test_support::{
	administrator, application, browser_context, catalog_wait, common, default_scratch, duty_tools,
	endpoint, environment, event_bus, federation, federation_clock, framework_serializers,
	isolated, late_subnode, mcp, native_database, native_request, nats, otlp, peer, pki,
	process_authority, secret_attachment, sender_schedule, settings, state, statements,
	tenant_openrouter, tenant_roots, tus, upstream, workload_pki,
};

#[path = "../src/apps/execution/tests/composite_keys.rs"]
mod composite_keys;
#[path = "../src/apps/execution/tests/migrations.rs"]
mod migrations;
#[path = "../src/apps/execution/tests/observation.rs"]
mod observation;
#[path = "../src/apps/execution/tests/postgres.rs"]
mod postgres;
#[path = "../src/apps/execution/tests/provider_suite.rs"]
mod providers;
#[path = "../src/apps/execution/tests/record_constraints.rs"]
mod record_constraints;
#[path = "../src/apps/execution/tests/persistence_suite.rs"]
mod reinhardt_persistence;
#[path = "../src/apps/execution/tests/startup_suite.rs"]
mod startup;
