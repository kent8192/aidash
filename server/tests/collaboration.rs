//! Consolidated integration test binary for the `collaboration` partition (ADR 0263).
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

#[path = "../src/apps/registry/workbench/tests/agent_workbenches.rs"]
mod agent_workbenches;
#[path = "../src/apps/workspaces/tests/conductor_scenarios_suite.rs"]
mod conducted_scenarios;
#[path = "../src/apps/registry/tests/domain_definitions.rs"]
mod domain_definitions;
#[path = "../src/apps/workspaces/tests/domain_duties.rs"]
mod domain_duties;
#[path = "../src/apps/workspaces/tests/journal_hybrid_cache.rs"]
mod journal_hybrid_cache;
#[path = "../src/apps/registry/tests/personal_agents.rs"]
mod personal_agents;
#[path = "../src/apps/registry/tests/provider_timeout_persistence.rs"]
mod provider_timeout_persistence;
#[path = "../src/apps/registry/tests/registry_and_execution_contracts.rs"]
mod registry_and_execution_contracts;
#[path = "../src/apps/registry/tests/provider_bindings.rs"]
mod registry_provider_bindings;
#[path = "../src/apps/workspaces/sse/tests/sse_delivery.rs"]
mod sse_delivery;
#[path = "../src/apps/registry/tests/tenant_registry_acceptance.rs"]
mod tenant_registry_acceptance;
#[path = "../src/apps/registry/tests/tool_registrations.rs"]
mod tool_registrations;
#[path = "../src/apps/registry/workbench/tests/workbench_regressions.rs"]
mod workbench_regressions;
