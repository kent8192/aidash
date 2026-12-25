//! Consolidated integration test binary for the `federation` partition (ADR 0269).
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

#[path = "../src/apps/federation/remote/tests/outbound_discovery.rs"]
mod outbound_discovery;
#[path = "../src/apps/federation/peer/tests/peer_authorization.rs"]
mod peer_authorization;
#[path = "../src/apps/federation/peer/tests/peer_execution.rs"]
mod peer_execution;
#[path = "../src/apps/federation/remote/tests/remote_admission.rs"]
mod remote_admission;
#[path = "../src/apps/federation/remote/tests/remote_grants.rs"]
mod remote_grants;
#[path = "../src/apps/federation/remote/tests/remote_reads.rs"]
mod remote_reads;
#[path = "../src/apps/federation/remote/tests/run_message_remote.rs"]
mod run_message_remote;
#[path = "../src/apps/federation/transactions/tests/protocol_acceptance.rs"]
mod transaction_acceptance;
#[path = "../src/apps/federation/transactions/tests/protocol_suite.rs"]
mod transaction_protocol;
#[path = "../src/apps/federation/transactions/tests/transactions.rs"]
mod transactions;
