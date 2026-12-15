//! Service functions for harness.
//!
//! Adapt application use cases for views, commands, and worker scopes.

pub(crate) mod area_association_backfill;
pub(crate) mod area_manifest_cleanup;
pub(crate) mod area_queue_sleep_backfill;
pub mod context_rules;
pub(crate) mod execution_event_backfill;
pub(crate) mod goal_backfill;
pub(crate) mod human_interaction;
pub(crate) mod input_ledger;
pub(crate) mod live_preview_backfill;
pub(crate) mod migration_backfill;
pub(crate) mod node_cancellations;
pub(crate) mod research_record_cleanup;
pub(crate) mod run_binding_backfill;
pub(crate) mod task_evidence;

pub use super::models::states;

pub(crate) mod external_agent_history;
pub(crate) mod external_agent_sign_in;
pub mod management;

pub mod bus;

pub mod capabilities;

pub mod openrouter;

pub mod provider;

pub mod runtime;

pub mod research;
pub(crate) mod web_request;

pub mod context;

pub(crate) mod accept;
pub mod frontend;
pub mod lifecycle;
pub mod schema;
pub mod worker;

pub mod metrics;

pub mod storage_usage;

pub(crate) mod execution_pod_command;
pub mod node_commands;
