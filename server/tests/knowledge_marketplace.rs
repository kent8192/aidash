//! Consolidated integration test binary for the `knowledge-marketplace` partition (ADR 0263).
#![recursion_limit = "256"]
#![allow(clippy::disallowed_methods, clippy::duplicate_mod)]

#[allow(unused_imports)]
pub use aidash_server_test_support::federation as peering;
#[allow(unused_imports)]
pub use aidash_server_test_support::{
	administrator, application, browser_context, catalog_wait, common, default_scratch, duty_tools,
	endpoint, environment, event_bus, federation, federation_clock, framework_serializers,
	isolated, late_subnode, mcp, native_database, native_request, nats, otlp, peer, pki, postgres,
	process_authority, secret_attachment, sender_schedule, settings, state, statements,
	tenant_openrouter, tenant_roots, tus, upstream, workload_pki,
};

#[path = "../src/apps/marketplace/tests/marketplace_authorization.rs"]
mod marketplace_authorization;
#[path = "../src/apps/marketplace/tests/recipient_tenant.rs"]
mod marketplace_recipient_tenant;
#[path = "../src/apps/knowledge/tests/semantic.rs"]
mod semantic;
