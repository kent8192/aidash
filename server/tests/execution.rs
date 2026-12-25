//! Consolidated integration test binary for the `execution` partition (ADR 0263).
#![recursion_limit = "256"]
#![allow(clippy::disallowed_methods, clippy::duplicate_mod)]

#[allow(unused_imports)]
pub use aidash_server_test_support::federation as peering;
#[allow(unused_imports)]
pub use aidash_server_test_support::{
	administrator, application, browser_context, catalog_wait, common, default_scratch, duty_tools,
	endpoint, environment, federation, federation_clock, framework_serializers, isolated,
	late_subnode, mcp, native_database, native_request, nats, otlp, peer, pki, postgres,
	process_authority, secret_attachment, sender_schedule, settings, state, statements,
	tenant_openrouter, tenant_roots, tus, upstream, workload_pki,
};

#[path = "../src/apps/execution/tests/agent_plugin_runs.rs"]
mod agent_plugin_runs;
#[path = "../src/apps/execution/tests/approval_judge.rs"]
mod approval_judge;
#[path = "../src/apps/execution/tests/commands.rs"]
mod commands;
#[path = "../src/apps/execution/tests/context_compaction.rs"]
mod context_compaction;
#[path = "../src/apps/execution/tests/context_journal.rs"]
mod context_journal;
#[path = "../src/apps/execution/capabilities/tests/core_capabilities.rs"]
mod core_capabilities;
#[path = "../src/apps/execution/tests/decision_journal.rs"]
mod decision_journal;
#[path = "../src/apps/execution/tests/egress_gateway.rs"]
mod egress_gateway;
#[path = "../src/apps/execution/tests/endpoint_suite.rs"]
mod endpoints;
#[path = "../src/apps/execution/tests/event_bus.rs"]
mod event_bus;
#[path = "../src/apps/execution/tests/framework_regressions.rs"]
mod framework_regressions;
#[path = "../src/apps/execution/generation/tests/generation.rs"]
mod generation;
#[path = "../src/apps/execution/generation/tests/generation_semantic.rs"]
mod generation_semantic;
#[path = "../src/apps/execution/tests/http_protection.rs"]
mod http_protection;
#[path = "../src/apps/execution/tests/inference_cancellation.rs"]
mod inference_cancellation;
#[path = "../src/apps/execution/tests/inference_progress.rs"]
mod inference_progress;
#[path = "../src/apps/execution/tests/multimodal_run.rs"]
mod multimodal_run;
#[path = "../src/apps/operations/tests/orchestration.rs"]
mod orchestration;
#[path = "../src/apps/execution/tests/outage_turn_wakes.rs"]
mod outage_turn_wakes;
#[cfg(unix)]
#[path = "../src/apps/execution/tests/preview_gateway.rs"]
mod preview_gateway;
#[path = "../src/apps/execution/tests/research_pdf.rs"]
mod research_pdf;
#[path = "../src/apps/execution/tests/run_message_finalization.rs"]
mod run_message_finalization;
#[path = "../src/apps/execution/tests/streaming.rs"]
mod streaming;
#[path = "../src/apps/execution/tests/tool_batches.rs"]
mod tool_batches;
#[path = "../src/apps/execution/tests/tool_dispatch.rs"]
mod tool_dispatch;
#[path = "../src/apps/execution/tests/tool_dispatch_runs.rs"]
mod tool_dispatch_runs;
#[path = "../src/apps/execution/tests/worker_activation.rs"]
mod worker_activation;
