//! Every table's place in Tenant and Workspace isolation (ADR 0284).
//!
//! A Tenant-owned table holds what all Workspaces of a Tenant share, and a
//! Workspace-owned table holds data that exists for exactly one Workspace. The
//! few global tables hold sign-in state, the key check of the secret store and
//! the migration ledger. A test compares this list with the migrated
//! database and fails on any table that is missing from it or classified
//! differently from its policies, so a migration that adds a table classifies
//! it here in the same change. A build that adds tables lists them itself, and
//! the same comparison (`classification/comparison.rs`) checks the combined
//! list.
//!
//! The list covers the `public` schema. The `runner` schema holds the Runner's
//! own journal, which only its login reaches and which names no owner.

/// How row-level security treats a table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Classification {
	/// Data of one Tenant: a `tenant_id` that references `tenants`, and the forced
	/// policy `tenant_isolation`.
	TenantOwned,
	/// Data of one Workspace: a `workspace_id` that references `workspaces`, and
	/// the forced policy `workspace_isolation`. A table that names the Tenant of
	/// the Workspace as well belongs here too.
	WorkspaceOwned,
	/// Sign-in identities and the installation's own bookkeeping, which belong
	/// to no Tenant: no row-level policy.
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

use Classification::{GlobalIdentityOrSystem, TenantOwned, WorkspaceOwned};

/// Every table the Community migrations create, grouped by app.
pub const TABLES: &[Table] = &[
	// workspaces
	table("workspaces", "tenants", TenantOwned),
	table("workspaces", "tenant_members", TenantOwned),
	table("workspaces", "tenant_invitations", TenantOwned),
	table("workspaces", "workspaces", WorkspaceOwned),
	table("workspaces", "workspace_members", WorkspaceOwned),
	table("workspaces", "uploads", WorkspaceOwned),
	table("workspaces", "workspace_files", WorkspaceOwned),
	table("workspaces", "duties", WorkspaceOwned),
	table("workspaces", "duty_advance_consents", WorkspaceOwned),
	table("workspaces", "duty_events", WorkspaceOwned),
	// identity
	table("identity", "identities", GlobalIdentityOrSystem),
	table("identity", "oidc_exchanges", GlobalIdentityOrSystem),
	table("identity", "credential_store_keys", GlobalIdentityOrSystem),
	table("identity", "mcp_client_sessions", GlobalIdentityOrSystem),
	table("identity", "mcp_protocol_sessions", GlobalIdentityOrSystem),
	table("identity", "credential_store_resources", TenantOwned),
	table("identity", "credential_store_versions", TenantOwned),
	table("identity", "plan_connections", TenantOwned),
	table("identity", "external_agent_profiles", TenantOwned),
	table("identity", "tenant_connections", TenantOwned),
	// registry
	table("registry", "tenant_models", TenantOwned),
	table("registry", "tenant_skills", TenantOwned),
	table("registry", "tenant_script_tools", TenantOwned),
	table("registry", "tenant_agents", TenantOwned),
	table("registry", "tenant_plugins", TenantOwned),
	table("registry", "plugin_data", WorkspaceOwned),
	table("registry", "configurator_sessions", TenantOwned),
	table("registry", "configurator_messages", TenantOwned),
	table("registry", "configurator_models", TenantOwned),
	table(
		"registry",
		"deployment_dependency_policy",
		GlobalIdentityOrSystem,
	),
	table("registry", "image_withdrawals", GlobalIdentityOrSystem),
	table(
		"registry",
		"public_image_inspections",
		GlobalIdentityOrSystem,
	),
	table("registry", "tenant_dependency_policies", TenantOwned),
	table("registry", "tenant_dependency_exceptions", TenantOwned),
	table("registry", "tenant_images", TenantOwned),
	table("registry", "workspace_image_approvals", WorkspaceOwned),
	table("registry", "dependency_evidence", TenantOwned),
	table("registry", "tenant_image_inspections", TenantOwned),
	table("registry", "tenant_image_decisions", TenantOwned),
	table("registry", "tenant_inspection_usage", TenantOwned),
	table("registry", "tenant_audit_events", TenantOwned),
	// execution
	table("execution", "tasks", WorkspaceOwned),
	table("execution", "task_state_events", WorkspaceOwned),
	table("execution", "task_goal_revisions", WorkspaceOwned),
	table("execution", "task_runs", WorkspaceOwned),
	table("execution", "task_specialists", WorkspaceOwned),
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
	table("execution", "run_activities", WorkspaceOwned),
	table("execution", "run_activity_contents", WorkspaceOwned),
	table("execution", "run_phase_transitions", WorkspaceOwned),
	table("execution", "execution_pods", WorkspaceOwned),
	table("execution", "package_cache_entries", TenantOwned),
	table("execution", "run_package_events", WorkspaceOwned),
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
