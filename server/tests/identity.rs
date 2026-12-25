//! Consolidated integration test binary for the `identity` partition (ADR 0263).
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

#[path = "../src/apps/identity/tests/approval_governs_use.rs"]
mod approval_governs_use;
#[path = "../src/apps/identity/tests/approval_preferences.rs"]
mod approval_preferences;
#[path = "../src/apps/identity/tests/dashboard_oidc.rs"]
mod dashboard_oidc;
#[path = "../src/apps/identity/tests/decision_counts.rs"]
mod decision_counts;
#[path = "../src/apps/identity/tests/declined_calls.rs"]
mod declined_calls;
#[path = "../src/apps/identity/tests/demo_data.rs"]
mod demo_data;
#[path = "../src/apps/identity/tests/desktop_auth.rs"]
mod desktop_auth;
#[path = "../src/apps/identity/tests/desktop_review.rs"]
mod desktop_review;
#[path = "../src/apps/identity/tests/execution_authorization.rs"]
mod execution_authorization;
#[path = "../src/apps/identity/tests/interaction_authorization.rs"]
mod interaction_authorization;
#[path = "../src/apps/identity/tests/oauth_clients.rs"]
mod oauth_clients;
#[path = "../src/apps/identity/tests/oauth_connections.rs"]
mod oauth_connections;
#[path = "../src/apps/identity/tests/other_node_reads.rs"]
mod other_node_reads;
#[path = "../src/apps/identity/tests/plan_connections.rs"]
mod plan_connections;
#[path = "../src/apps/identity/tests/domain_policy.rs"]
mod policy;
#[path = "../src/apps/identity/tests/provider_authorizations.rs"]
mod provider_authorizations;
#[path = "../src/apps/identity/tests/receiving_keys.rs"]
mod receiving_keys;
#[path = "../src/apps/identity/tests/resource_authorization.rs"]
mod resource_authorization;
#[path = "../src/apps/identity/tests/run_control.rs"]
mod run_control;
#[path = "../src/apps/identity/tests/safety_stop.rs"]
mod safety_stop;
#[path = "../src/apps/identity/tests/scoped_remote_execution.rs"]
mod scoped_remote_execution;
#[path = "../src/apps/identity/tests/secret_readiness.rs"]
mod secret_readiness;
#[path = "../src/apps/identity/tests/site_signins.rs"]
mod site_signins;
#[path = "../src/apps/identity/tests/state_latency.rs"]
mod state_latency;
#[path = "../src/apps/identity/tests/state_light_runs.rs"]
mod state_light_runs;
#[path = "../src/apps/identity/tests/state_statement_count.rs"]
mod state_statement_count;
#[path = "../src/apps/identity/tests/thread_statement_count.rs"]
mod thread_statement_count;
