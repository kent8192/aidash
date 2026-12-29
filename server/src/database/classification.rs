//! Every table's place in Workspace isolation (ADR 0281).
//!
//! A Workspace-owned table holds data that exists for exactly one Workspace;
//! the few global tables hold sign-in state, the key check of the secret store
//! and the migration ledger. A test compares this list with the migrated
//! database and fails on any table that is missing from it or classified
//! differently from its policies, so a migration that adds a table classifies
//! it here in the same change. A build that adds tables lists them itself, and
//! the same comparison (`classification/comparison.rs`) checks the combined
//! list.
//!
//! The list covers the `public` schema. The `runner` schema holds the Runner's
//! own journal, which only its login reaches and which names no Workspace.

/// How row-level security treats a table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Classification {
	/// Data of one Workspace: a `workspace_id` that references `workspaces`, and
	/// the forced row-level policy.
	WorkspaceOwned,
	/// Sign-in identities and the installation's own bookkeeping, which belong
	/// to no Workspace: no row-level policy.
	GlobalIdentityOrSystem,
}

/// One table of a build's migrations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Table {
	pub app: &'static str,
	pub name: &'static str,
	pub classification: Classification,
}

pub const fn table(app: &'static str, name: &'static str, classification: Classification) -> Table {
	Table {
		app,
		name,
		classification,
	}
}

use Classification::{GlobalIdentityOrSystem, WorkspaceOwned};

/// Every table the Community migrations create, grouped by app.
pub const TABLES: &[Table] = &[
	// workspaces
	table("workspaces", "workspaces", WorkspaceOwned),
	table("workspaces", "workspace_members", WorkspaceOwned),
	table("workspaces", "workspace_invitations", WorkspaceOwned),
	table("workspaces", "uploads", WorkspaceOwned),
	table("workspaces", "workspace_files", WorkspaceOwned),
	table("workspaces", "duties", WorkspaceOwned),
	table("workspaces", "duty_advance_consents", WorkspaceOwned),
	table("workspaces", "duty_events", WorkspaceOwned),
	// identity
	table("identity", "identities", GlobalIdentityOrSystem),
	table("identity", "oidc_exchanges", GlobalIdentityOrSystem),
	table("identity", "credential_store_keys", GlobalIdentityOrSystem),
	table("identity", "credential_store_resources", WorkspaceOwned),
	table("identity", "credential_store_versions", WorkspaceOwned),
	table("identity", "plan_connections", WorkspaceOwned),
	table("identity", "workspace_connections", WorkspaceOwned),
	// registry
	table("registry", "workspace_models", WorkspaceOwned),
	table("registry", "workspace_skills", WorkspaceOwned),
	table("registry", "script_tools", WorkspaceOwned),
	table("registry", "workspace_agents", WorkspaceOwned),
	table("registry", "plugins", WorkspaceOwned),
	table("registry", "plugin_data", WorkspaceOwned),
	// execution
	table("execution", "tasks", WorkspaceOwned),
	table("execution", "task_goal_revisions", WorkspaceOwned),
	table("execution", "task_runs", WorkspaceOwned),
	table("execution", "task_help_requests", WorkspaceOwned),
	table("execution", "work_claims", WorkspaceOwned),
	table("execution", "work_claim_renewals", WorkspaceOwned),
	table("execution", "messages", WorkspaceOwned),
	table("execution", "run_notices", WorkspaceOwned),
	table("execution", "artifacts", WorkspaceOwned),
	table("execution", "completion_candidates", WorkspaceOwned),
	table("execution", "judgment_attempts", WorkspaceOwned),
	table("execution", "inference_attempts", WorkspaceOwned),
	table("execution", "external_operations", WorkspaceOwned),
	table("execution", "tool_consents", WorkspaceOwned),
	table("execution", "egress_grants", WorkspaceOwned),
	table("execution", "script_calls", WorkspaceOwned),
	// knowledge
	table("knowledge", "memory_notes", WorkspaceOwned),
	table("knowledge", "collections", WorkspaceOwned),
	table("knowledge", "collection_rules", WorkspaceOwned),
	table("knowledge", "collection_records", WorkspaceOwned),
	table("knowledge", "collection_record_versions", WorkspaceOwned),
	table("knowledge", "collection_unique_values", WorkspaceOwned),
	// Reinhardt's migration ledger
	table("reinhardt", "reinhardt_migrations", GlobalIdentityOrSystem),
];

#[cfg(test)]
mod tests;
