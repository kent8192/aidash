//! Provider adapters use native HTTP server and client fixtures.
#![allow(clippy::disallowed_methods)]
// Fixtures reach the database outside a tenancy scope.
// The Run fixtures and the adapter fixtures each load the shared upstream
// server module; both copies are independent and stateless.
#![allow(clippy::duplicate_mod)]
#[path = "agent_turns.rs"]
mod agent_turns;
#[allow(unused_imports)]
use aidash_server_test_support::fixtures as common;
#[path = "provider_fixtures.rs"]
mod provider_fixtures;
#[path = "provider_responses.rs"]
mod provider_responses;
#[path = "provider_runs.rs"]
mod provider_runs;
#[path = "provider_streams.rs"]
mod provider_streams;
#[path = "provider_timeouts.rs"]
mod provider_timeouts;
#[allow(clippy::module_inception)] // Preserve historical providers::providers path inside persistence.
#[path = "providers.rs"]
mod providers;
#[allow(unused_imports)]
use aidash_server_test_support::tenant_openrouter;
