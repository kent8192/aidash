//! Shared integration test fixtures for `aidash-server` and `aidash-enterprise-server` (ADR 0263).
//!
//! Consolidated into a workspace crate so the ten server integration binaries
//! and Enterprise server tests compile and link fixtures once instead of via
//! dozens of `#[path = "..."]` inclusions.
#![allow(clippy::disallowed_methods, dead_code, unused_imports)]

pub use aidash_test_infra::{
	default_scratch, environment, migrations, nats, pki, postgres, process_authority, workload_pki,
};

pub mod administrator;
pub mod application;
pub mod browser_context;
pub mod catalog_wait;
pub mod duty_tools;
pub mod endpoint;
pub mod event_bus;
pub mod federation;
pub mod federation_clock;
pub mod fixtures;
pub mod framework_serializers;
pub mod isolated;
pub mod late_subnode;
pub mod mcp;
pub mod native_database;
pub mod native_request;
pub mod otlp;
pub mod peer;
pub mod secret_attachment;
pub mod sender_schedule;
pub mod settings;
pub mod state;
pub mod statements;
pub mod tenant_openrouter;
pub mod tenant_roots;
pub mod tus;
pub mod upstream;

/// Alias matching the historical `mod common;` import name in integration suites.
pub use fixtures as common;
