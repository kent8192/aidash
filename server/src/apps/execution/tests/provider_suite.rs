//! Provider adapters use native HTTP server and client fixtures.
#![recursion_limit = "256"] // Layout of nested agent_turns futures exceeds 128 queries.
#![allow(clippy::disallowed_methods)]
// Fixtures reach the database outside a tenancy scope.
// The Run fixtures and the adapter fixtures each load the shared upstream
// server module; both copies are independent and stateless.
#![allow(clippy::duplicate_mod)]
#[path = "agent_turns.rs"]
mod agent_turns;
#[path = "support/fixtures.rs"]
mod common;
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
#[path = "providers.rs"]
mod providers;
#[path = "support/tenant_openrouter.rs"]
mod tenant_openrouter;
