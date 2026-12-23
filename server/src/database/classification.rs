//! Every table's place in Tenant isolation (#223, #263).
//!
//! A Tenant-owned table holds data that exists for exactly one Tenant; a
//! Deployment-wide table holds data that belongs to no Tenant. A test compares
//! this list with the migrated database and fails on any table that is missing
//! from it or classified differently from its policies, so a migration that
//! adds a table classifies it here in the same change. A build that adds
//! tables lists them itself and hands its list over through
//! [`Extension::tables`](crate::bootstrap::build::Extension::tables); the same
//! comparison (`classification/comparison.rs`) checks the combined list.

/// How row-level security treats a table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Classification {
	/// Tenant-owned, with the forced row-level policy enforced.
	TenantOwned,
	/// Deployment-wide: no row-level policy.
	DeploymentWide,
}

/// Why purging a Tenant leaves a Tenant-owned table's rows in place (ADR 0061).
/// Every Tenant-owned table without this marker is purged, so a new table is
/// purged unless it declares otherwise.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Retained {
	/// The Tenant's administration history, authorization decisions, policy
	/// revisions and catalog history. It is kept for the Deployment's audit retention period
	/// after the purge and then deleted. Nothing purged may be referenced from
	/// it, so no purged row blocks it and it blocks no purge.
	AuditHistory,
	/// A pointer to the Tenant's tombstone that the Deployment still needs:
	/// the identity's Personal Tenant link, which keeps sign-in from
	/// provisioning another Personal Tenant for an identity that deleted its own.
	Tombstone,
}

/// One table of the Community workspace's migrations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Table {
	pub app: &'static str,
	pub name: &'static str,
	pub classification: Classification,
	/// Set only on a Tenant-owned table that purge keeps.
	pub retained: Option<Retained>,
	/// Set only on a Deployment-wide table whose rows name a Tenant in a
	/// `tenant` column and that purge deletes, such as a pending authorization
	/// flow that holds a secret of the Tenant's.
	pub names_tenant: bool,
}

impl Table {
	/// Whether purging a Tenant deletes its rows of this table.
	pub const fn purged(&self) -> bool {
		(matches!(self.classification, Classification::TenantOwned) && self.retained.is_none())
			|| self.names_tenant
	}

	/// Whether the table is audit history, kept after the purge for a period.
	pub const fn audit_history(&self) -> bool {
		matches!(self.retained, Some(Retained::AuditHistory))
	}
}

/// The tables whose rows purge deletes, Community's and the build's own (#266),
/// in list order.
pub fn purged() -> impl Iterator<Item = &'static str> {
	crate::bootstrap::build::current()
		.tables()
		.filter(|table| table.purged())
		.map(|table| table.name)
}

/// The audit history tables, Community's and the build's own, in list order.
pub fn audit_history() -> impl Iterator<Item = &'static str> {
	crate::bootstrap::build::current()
		.tables()
		.filter(|table| table.audit_history())
		.map(|table| table.name)
}

/// Nullable references that purge clears before it deletes a Tenant's rows. A
/// Registration Request is Deployment-wide and expires on its own, so it
/// outlives the Invitation it was made with, which goes with the Tenant.
pub const UNLINKED: &[crate::database::purge::Unlink] =
	&[("dashboard_registration_requests", "invitation_id")];

pub const fn table(app: &'static str, name: &'static str, classification: Classification) -> Table {
	Table {
		app,
		name,
		classification,
		retained: None,
		names_tenant: false,
	}
}

/// A Deployment-wide table whose rows name a Tenant and that purge deletes.
const fn named(app: &'static str, name: &'static str) -> Table {
	Table {
		app,
		name,
		classification: Classification::DeploymentWide,
		retained: None,
		names_tenant: true,
	}
}

const fn audit(app: &'static str, name: &'static str) -> Table {
	Table {
		app,
		name,
		classification: Classification::TenantOwned,
		retained: Some(Retained::AuditHistory),
		names_tenant: false,
	}
}

const fn tombstone(app: &'static str, name: &'static str) -> Table {
	Table {
		app,
		name,
		classification: Classification::TenantOwned,
		retained: Some(Retained::Tombstone),
		names_tenant: false,
	}
}

use Classification::{DeploymentWide, TenantOwned};

/// Every table the Community migrations create, grouped by app.
pub const TABLES: &[Table] = &[
	// execution
	table("execution", "subnode_journal_events", TenantOwned),
	table("execution", "subnode_journal_items", TenantOwned),
	table("execution", "subnode_journal_participants", TenantOwned),
	table("execution", "drive_job_staging", TenantOwned),
	table("execution", "drive_job_blobs", TenantOwned),
	table("execution", "drive_read_dependencies", TenantOwned),
	table("execution", "drive_snapshot_pins", TenantOwned),
	table("execution", "drive_csv_keys", TenantOwned),
	table("execution", "drive_run_reads", TenantOwned),
	table("execution", "drive_jobs", TenantOwned),
	table("execution", "drive_trash", TenantOwned),
	table("execution", "drive_entries", TenantOwned),
	table("execution", "drive_versions", TenantOwned),
	table("execution", "drives", TenantOwned),
	// undecodable activation messages, before any Tenant is known
	table("execution", "activation_quarantine", DeploymentWide),
	table("execution", "context_compaction_attempts", TenantOwned),
	table("execution", "core_execution_scopes", TenantOwned),
	table("execution", "core_blobs", TenantOwned),
	table("execution", "core_blob_uploads", TenantOwned),
	table("execution", "core_blob_deletions", TenantOwned),
	table("execution", "core_tus_uploads", TenantOwned),
	table("execution", "core_tus_upload_parts", TenantOwned),
	table("execution", "core_blob_references", TenantOwned),
	table("execution", "execution_task_pods", TenantOwned),
	table("execution", "execution_task_layers", TenantOwned),
	table("execution", "execution_space_base_blobs", TenantOwned),
	table("execution", "execution_layer_captures", TenantOwned),
	table("execution", "execution_layer_checkpoints", TenantOwned),
	table("execution", "execution_layer_stint_ends", TenantOwned),
	table("execution", "execution_task_layer_commands", TenantOwned),
	table("execution", "execution_task_layer_sources", TenantOwned),
	table("execution", "execution_task_capacity_waits", TenantOwned),
	table("execution", "execution_task_settlements", TenantOwned),
	table(
		"execution",
		"execution_external_effect_acknowledgements",
		TenantOwned,
	),
	table("execution", "execution_space_base_versions", TenantOwned),
	table("execution", "core_objects", TenantOwned),
	table("execution", "core_previews", TenantOwned),
	table("execution", "core_preview_tickets", TenantOwned),
	table("execution", "core_preview_sessions", TenantOwned),
	table("execution", "core_live_previews", TenantOwned),
	table("execution", "dependency_outages", TenantOwned),
	table("execution", "core_preview_limits", TenantOwned),
	table("execution", "core_operations", TenantOwned),
	table("execution", "egress_requests", TenantOwned),
	table("execution", "egress_scope_state", TenantOwned),
	table("execution", "egress_scope_daily", TenantOwned),
	audit("execution", "egress_usage_daily"),
	table("execution", "egress_scope_connections", TenantOwned),
	table("execution", "egress_run_revocations", TenantOwned),
	table("execution", "workload_egress_credentials", TenantOwned),
	table("execution", "agent_plugin_data", TenantOwned),
	table("execution", "egress_scope_events", TenantOwned),
	table("execution", "egress_scope_refusals", TenantOwned),
	table("execution", "external_agent_exchanges", TenantOwned),
	table("execution", "external_agent_profiles", TenantOwned),
	table("execution", "external_agent_profile_waits", TenantOwned),
	table("execution", "external_agent_aimd_signals", TenantOwned),
	table("execution", "core_quotas", TenantOwned),
	// The Deployment's row and Deployment Administrators' per-Tenant overrides (#1168).
	named("execution", "core_capacity_limits"),
	table("execution", "core_records", TenantOwned),
	table("execution", "core_requests", TenantOwned),
	table("execution", "core_runs", TenantOwned),
	// Decision Evidence (#290) belongs to its Run, like the Context Journal.
	table("execution", "approval_observer_settings", TenantOwned),
	table("execution", "approval_observations", TenantOwned),
	table("execution", "approval_observation_attempts", TenantOwned),
	table("execution", "approval_observation_population", TenantOwned),
	table("execution", "decision_attempts", TenantOwned),
	table("execution", "decision_evidence", TenantOwned),
	// One immutable trusted runner pin per Deployment; configuration, not Tenant data or audit.
	table("execution", "runner_allocation_journals", DeploymentWide),
	// per-model token statistics without Tenant content
	table("execution", "events", TenantOwned),
	table("execution", "generation_budgets", TenantOwned),
	table("execution", "generation_embedding_usage", TenantOwned),
	table("execution", "generation_history", TenantOwned),
	table("execution", "generation_policies", TenantOwned),
	table("execution", "generation_policy_history", TenantOwned),
	table("execution", "generation_remote_dispatches", TenantOwned),
	table("execution", "generation_remote_finalizations", TenantOwned),
	table("execution", "generation_remote_intents", TenantOwned),
	table("execution", "node_cancellation_jobs", TenantOwned),
	table(
		"identity",
		"authorization_remote_terminal_receipts",
		TenantOwned,
	),
	table("execution", "generation_remote_usage", TenantOwned),
	table("execution", "generation_requests", TenantOwned),
	table("execution", "generation_usage", TenantOwned),
	table("execution", "human_requests", TenantOwned),
	// inbound event deduplication
	table("execution", "inbox", DeploymentWide),
	table("execution", "inference_attempts", TenantOwned),
	table("execution", "inference_progress", TenantOwned),
	table("execution", "cache_diagnostics", TenantOwned),
	table("execution", "cache_daily", TenantOwned),
	table("execution", "inference_usage", TenantOwned),
	table("execution", "model_calls", TenantOwned),
	table("execution", "invocations", TenantOwned),
	// recorded ends of Research account holders' agreements (ADR 0058)
	table("execution", "run_activations", TenantOwned),
	table("execution", "run_context_events", TenantOwned),
	table("execution", "run_context_journals", TenantOwned),
	table("execution", "run_inputs", TenantOwned),
	// a Run's worker lease clock, one row per leased Run (#1847)
	table("execution", "run_leases", TenantOwned),
	// a Run's inbox head; admission locks it instead of the Run row (#1847)
	table("execution", "run_inbox_heads", TenantOwned),
	// the right to write a Card's team state (#1847, ADR 0222)
	table("execution", "card_heads", TenantOwned),
	// a Card's Conductor Requests, written only under its head (ADR 0240)
	table("execution", "conductor_request_ledgers", TenantOwned),
	// a team-wide stop's effect left for the Card Writer (#1847)
	table("execution", "card_effects", TenantOwned),
	// a Work Queue judgment handoff applied by the Card Writer (#2016, ADR 0233)
	table("execution", "card_judge_requests", TenantOwned),
	// a finishing Run's request to have its Card's held work settled (#1847)
	table("execution", "run_interventions", TenantOwned),
	table("execution", "card_intervention_requests", TenantOwned),
	table("execution", "settle_requests", TenantOwned),
	// Safety Stop audit and replay receipts; no key to a Run (ADR 0101)
	audit("execution", "run_safety_stops"),
	table("execution", "run_task_snapshots", TenantOwned),
	table("execution", "subnodes", TenantOwned),
	// one Agent's awake stretches on a Task (#1009, ADR 0141)
	table("execution", "stints", TenantOwned),
	table("execution", "subnode_members", TenantOwned),
	table("execution", "subnode_operation_receipts", TenantOwned),
	table("execution", "subnode_limits", TenantOwned),
	// the Task's execution record, formerly `runs` (#1009, ADR 0141)
	table("execution", "task_executions", TenantOwned),
	table("execution", "url_intents", TenantOwned),
	// federation
	// cross-node transaction plumbing
	table("federation", "atomic_authority_attempts", DeploymentWide),
	table("federation", "atomic_coordinators", DeploymentWide),
	table("federation", "atomic_gate", DeploymentWide),
	table("federation", "atomic_history", DeploymentWide),
	table("federation", "atomic_participants", DeploymentWide),
	table("federation", "atomic_preflights", DeploymentWide),
	table("federation", "atomic_subjects", DeploymentWide),
	table("federation", "atomic_votes", DeploymentWide),
	table(
		"federation",
		"authorization_peer_mapping_history",
		TenantOwned,
	),
	table("federation", "authorization_peer_mappings", TenantOwned),
	table("federation", "authorization_remote_admissions", TenantOwned),
	table(
		"federation",
		"authorization_remote_grant_reads",
		TenantOwned,
	),
	table("federation", "authorization_remote_grants", TenantOwned),
	table("federation", "delegations", TenantOwned),
	// Token identifiers a receiving Node has seen; replay refusal state (#989).
	table("federation", "federation_token_ids", TenantOwned),
	// Node Registrations and their revisions: the receiving Node's Tenant
	// decides whom its Node accepts (#241). Receiver-local keysets share that
	// same Tenant RLS boundary; key learning creates no Deployment-wide trust.
	table("federation", "node_registration_history", TenantOwned),
	table("federation", "node_registrations", TenantOwned),
	table("federation", "deployment_key_rollovers", DeploymentWide),
	table("federation", "remote_run_message_fences", TenantOwned),
	// identity
	table("identity", "authorization_bundles", TenantOwned),
	table("identity", "authorization_catalog", TenantOwned),
	table("identity", "catalog_approval_requests", TenantOwned),
	audit("identity", "authorization_catalog_history"),
	table("identity", "authorization_credentials", TenantOwned),
	audit("identity", "authorization_decision_counts"),
	audit("identity", "authorization_decisions"),
	table("identity", "authorization_execution", TenantOwned),
	table("identity", "authorization_publications", TenantOwned),
	table("identity", "authorization_remote_commands", TenantOwned),
	table("identity", "authorization_remote_execution", TenantOwned),
	table("identity", "authorization_remote_outputs", TenantOwned),
	audit("identity", "authorization_revisions"),
	table("identity", "authorization_run_inputs", TenantOwned),
	table("identity", "authorization_run_outputs", TenantOwned),
	table("identity", "authorization_run_reads", TenantOwned),
	table("identity", "authorization_run_registry_reads", TenantOwned),
	table("identity", "authorization_run_remote_reads", TenantOwned),
	table("identity", "authorization_task_origins", TenantOwned),
	table("identity", "authorization_threads", TenantOwned),
	// the Master Key check
	table("identity", "credential_store_keys", DeploymentWide),
	table("identity", "credential_store_resources", TenantOwned),
	table("identity", "retired_secret_names", DeploymentWide),
	table("identity", "credential_store_versions", TenantOwned),
	audit("identity", "dashboard_administration_history"),
	table("identity", "dashboard_execution_origins", TenantOwned),
	// External Identities
	table("identity", "dashboard_identities", DeploymentWide),
	// restorations asked of the common authentication service
	table("identity", "identity_restorations", DeploymentWide),
	// sign-in state
	table("identity", "dashboard_login_transactions", DeploymentWide),
	// back-channel logout
	table("identity", "dashboard_logout_tokens", DeploymentWide),
	table("identity", "dashboard_mappings", TenantOwned),
	// Host Access reservations are Deployment-wide.
	table(
		"identity",
		"bootstrap_deployment_administrator_reservations",
		DeploymentWide,
	),
	table(
		"identity",
		"deployment_administrator_tokens",
		DeploymentWide,
	),
	// Deployment Administrator grants
	table(
		"identity",
		"dashboard_deployment_administrator_grants",
		DeploymentWide,
	),
	// Registration Requests
	table(
		"identity",
		"dashboard_registration_requests",
		DeploymentWide,
	),
	// sessions
	table("identity", "dashboard_sessions", DeploymentWide),
	// the digests of the Demo data the `demo-data` command finished loading
	table("identity", "demo_data_loads", DeploymentWide),
	// a Tenant reservation from Demo data or Host Access, spent by sign-in
	table("identity", "demo_reservations", TenantOwned),
	// The Tenant each Demo data structure key was assigned. Purge keeps this
	// pointer: a later load resolves the purged Tenant through it and, seeing
	// the Tenant deleted, leaves it deleted instead of creating a replacement.
	table("identity", "demo_tenants", DeploymentWide),
	// desktop sign-in
	table("identity", "desktop_handoffs", DeploymentWide),
	// desktop sessions
	table("identity", "desktop_refresh_credentials", DeploymentWide),
	// MCP client sign-in (#1207)
	table("identity", "mcp_authorization_requests", DeploymentWide),
	// MCP client sessions and their rotating refresh tokens
	table("identity", "mcp_refresh_credentials", DeploymentWide),
	table("identity", "mcp_sessions", DeploymentWide),
	// Node names are never reused and name the receiving Node's Tenant before
	// any scope opens (#241)
	table("identity", "node_names", DeploymentWide),
	table("identity", "cell_directory_cells", DeploymentWide),
	table("identity", "cell_node_copies", TenantOwned),
	table("identity", "cell_home_revisions", TenantOwned),
	table("identity", "nodes", TenantOwned),
	// Deletion history outlives Node data and is expired by the audit sweep.
	audit("identity", "node_deletions"),
	// a person's own Approval Mode and Approval Rules (ADR 0076)
	table("identity", "identity_approval_preferences", TenantOwned),
	table("identity", "identity_approval_rules", TenantOwned),
	table("identity", "identity_thread_approval_modes", TenantOwned),
	// the approval Decider a Tenant chose for the Auto Approval Mode (ADR 0077)
	table("identity", "identity_tenant_approval_settings", TenantOwned),
	// the identity's one Personal Tenant, read at sign-in; purge keeps it, or
	// signing in would provision a new Personal Tenant for an identity that deleted its own
	tombstone("identity", "personal_tenants"),
	// pending Sign in with ChatGPT flows bound to a browser, like sign-in state
	named("identity", "plan_authorizations"),
	// this Deployment's Plan Connection host ID
	table("identity", "plan_connection_hosts", DeploymentWide),
	table("identity", "plan_connections", TenantOwned),
	table("identity", "plan_connection_refresh_claims", TenantOwned),
	table("identity", "oauth_connections", TenantOwned),
	table("identity", "oauth_connection_refresh_claims", TenantOwned),
	table("identity", "remote_connection_calls", TenantOwned),
	table("identity", "oauth_authorizations", TenantOwned),
	table("identity", "oauth_dynamic_clients", TenantOwned),
	// pending OAuth flows bound to a browser, like sign-in state
	named("identity", "provider_authorizations"),
	table("identity", "provider_credential_bindings", TenantOwned),
	table("identity", "provider_credentials", TenantOwned),
	table("identity", "provider_credential_claims", TenantOwned),
	table("identity", "run_plan_connections", TenantOwned),
	table("identity", "run_provider_credentials", TenantOwned),
	table("identity", "tenant_invitations", TenantOwned),
	table("identity", "tenant_data_protection", TenantOwned),
	table("identity", "tenant_instructions", TenantOwned),
	table("identity", "tenant_execution_settings", TenantOwned),
	table("identity", "tenant_embedding_settings", TenantOwned),
	table("identity", "budgets", TenantOwned),
	table("identity", "budget_notices", TenantOwned),
	table("identity", "budget_spend", TenantOwned),
	table("identity", "budget_lineage", TenantOwned),
	table("identity", "node_instructions", TenantOwned),
	// policy revisions outlive the purge for the audit retention period (ADR 0061)
	audit("identity", "tenant_data_protection_history"),
	// Tenant Secret metadata (ADR 0051); the values are in the Secret Store
	table("identity", "tenant_secrets", TenantOwned),
	table("identity", "tenant_secret_claims", TenantOwned),
	table("identity", "oauth_clients", TenantOwned),
	// Saved Site Sign-in metadata (ADR 0164); the values are in the Secret Store
	table("identity", "site_signins", TenantOwned),
	table("identity", "site_signin_claims", TenantOwned),
	table("identity", "connection_scope_ceilings", TenantOwned),
	// Tenant Deletions outlive purge and are read while the Tenant refuses everyone (ADR 0060)
	table("identity", "tenant_deletions", DeploymentWide),
	// Tenant root records: the Deployment's list of Tenants (ADR 0050)
	table("identity", "tenants", DeploymentWide),
	// knowledge
	table("knowledge", "drive_index_builds", TenantOwned),
	table("knowledge", "drive_index_files", TenantOwned),
	table("knowledge", "drive_index_inputs", TenantOwned),
	table("knowledge", "drive_index_parts", TenantOwned),
	table("knowledge", "drive_index_requests", TenantOwned),
	table("knowledge", "drive_passages", TenantOwned),
	table("knowledge", "embedding_attempts", TenantOwned),
	table("knowledge", "memory_bank_decay", TenantOwned),
	table("knowledge", "memory_bank_policy_changes", TenantOwned),
	table("knowledge", "memory_bank_settings", TenantOwned),
	table("knowledge", "memory_banks", TenantOwned),
	table("knowledge", "memory_candidate_reviews", TenantOwned),
	table("knowledge", "memory_candidates", TenantOwned),
	table("knowledge", "memory_closing_prefixes", TenantOwned),
	table("knowledge", "memory_dependencies", TenantOwned),
	table("knowledge", "memory_engine_jobs", TenantOwned),
	table("knowledge", "memory_history", TenantOwned),
	table("knowledge", "memory_journal_proofs", TenantOwned),
	// the learning discovery cursor
	table("knowledge", "memory_learning_discovery", DeploymentWide),
	table("knowledge", "memory_document_reads", TenantOwned),
	table("knowledge", "memory_remote_document_reads", TenantOwned),
	table("knowledge", "memory_synonyms", TenantOwned),
	table("knowledge", "memory_documents", TenantOwned),
	table("knowledge", "memory_document_versions", TenantOwned),
	table("knowledge", "memory_amendments", TenantOwned),
	table("knowledge", "memory_dreaming_routes", TenantOwned),
	table("knowledge", "memory_dreaming_usage", TenantOwned),
	table("knowledge", "memory_sources", TenantOwned),
	table("knowledge", "memory_sharing_grants", TenantOwned),
	table("knowledge", "memory_document_sources", TenantOwned),
	table("knowledge", "memory_revocation_fences", TenantOwned),
	table("knowledge", "memory_distilled_candidates", TenantOwned),
	table(
		"knowledge",
		"memory_distilled_candidate_sources",
		TenantOwned,
	),
	table("knowledge", "memory_fact_supersessions", TenantOwned),
	table("knowledge", "memory_fact_supersession_sources", TenantOwned),
	table("knowledge", "memory_fact_undo_pins", TenantOwned),
	table("knowledge", "memory_reconciliation_states", TenantOwned),
	table("knowledge", "memory_verified_counter_evidence", TenantOwned),
	table("knowledge", "memory_learning_enrollments", TenantOwned),
	table("knowledge", "memory_model_attempts", TenantOwned),
	table("knowledge", "memory_model_operations", TenantOwned),
	table("knowledge", "memory_participants", TenantOwned),
	table("knowledge", "memory_publications", TenantOwned),
	table("knowledge", "memory_purge_jobs", TenantOwned),
	table("knowledge", "memory_receipts", TenantOwned),
	table("knowledge", "memory_receiver_caches", TenantOwned),
	table("knowledge", "memory_remote_read_gates", TenantOwned),
	table("knowledge", "memory_remote_reads", TenantOwned),
	table("knowledge", "memory_run_bindings", TenantOwned),
	table("knowledge", "memory_run_read_gates", TenantOwned),
	table("knowledge", "memory_run_reads", TenantOwned),
	table("knowledge", "memory_task_participants", TenantOwned),
	table("knowledge", "memory_tenant_scope", TenantOwned),
	table("knowledge", "memory_unit_origins", TenantOwned),
	table("knowledge", "memory_unit_retention", TenantOwned),
	table("knowledge", "memory_unit_run_origins", TenantOwned),
	table("knowledge", "memory_units", TenantOwned),
	table("knowledge", "semantic_collections", TenantOwned),
	table("knowledge", "semantic_entries", TenantOwned),
	table("knowledge", "semantic_image_ledgers", TenantOwned),
	table("knowledge", "semantic_image_publications", TenantOwned),
	table("knowledge", "semantic_history", TenantOwned),
	table("knowledge", "semantic_indexes", TenantOwned),
	table("knowledge", "semantic_points", TenantOwned),
	table("knowledge", "semantic_remote_attempts", TenantOwned),
	table("knowledge", "semantic_remote_operations", TenantOwned),
	table("knowledge", "semantic_remote_reads", TenantOwned),
	table("knowledge", "semantic_remote_receipts", TenantOwned),
	table("knowledge", "semantic_run_reads", TenantOwned),
	// vector collections per embedding dimension
	table("knowledge", "semantic_vector_collections", DeploymentWide),
	table("knowledge", "semantic_vectors", TenantOwned),
	// marketplace
	// what the Marketplace offers
	table("marketplace", "marketplace_app_packages", DeploymentWide),
	table("marketplace", "marketplace_audiences", DeploymentWide),
	table("marketplace", "marketplace_consents", DeploymentWide),
	table("marketplace", "marketplace_installations", TenantOwned),
	table("marketplace", "marketplace_provenance", DeploymentWide),
	table("marketplace", "marketplace_requests", TenantOwned),
	table("marketplace", "marketplace_revisions", TenantOwned),
	table("marketplace", "marketplace_versions", DeploymentWide),
	// registry
	table("registry", "agent_draft_registrations", TenantOwned),
	table("registry", "agent_draft_shares", TenantOwned),
	table("registry", "agent_drafts", TenantOwned),
	table("registry", "agent_incident_events", TenantOwned),
	table("registry", "agent_incidents", TenantOwned),
	table("registry", "agent_knowledge", TenantOwned),
	table("registry", "agent_knowledge_images", TenantOwned),
	table("registry", "agent_knowledge_extractions", TenantOwned),
	table("registry", "agent_knowledge_texts", TenantOwned),
	table("registry", "agent_plugin_copies", TenantOwned),
	table("registry", "marketplace_plugin_recalls", DeploymentWide),
	table(
		"marketplace",
		"marketplace_playbook_recalls",
		DeploymentWide,
	),
	table("registry", "agent_test_limits", TenantOwned),
	table("registry", "agent_test_profiles", TenantOwned),
	table("registry", "agent_test_sessions", TenantOwned),
	table("registry", "registry", TenantOwned),
	table("registry", "registry_agent_model_refs", TenantOwned),
	table("registry", "registry_agent_resource_refs", TenantOwned),
	table("registry", "registry_memory_role_refs", TenantOwned),
	table("registry", "registry_requests", TenantOwned),
	table("registry", "script_tool_dependencies", TenantOwned),
	table("registry", "script_tool_tests", TenantOwned),
	table("registry", "script_tool_invocations", TenantOwned),
	table("registry", "script_tool_agent_calls", TenantOwned),
	// reinhardt
	// the migration ledger
	table("reinhardt", "reinhardt_migrations", DeploymentWide),
	// workspaces
	table("workspaces", "app_notifications", TenantOwned),
	table("workspaces", "app_read_audit", TenantOwned),
	table("workspaces", "app_run_reads", TenantOwned),
	table("workspaces", "channel_attachments", TenantOwned),
	table("workspaces", "channel_message_context", TenantOwned),
	table("workspaces", "collections", TenantOwned),
	table("workspaces", "app_serving_versions", TenantOwned),
	table("workspaces", "app_placements", TenantOwned),
	table("workspaces", "app_placement_changes", TenantOwned),
	table("workspaces", "app_pins", TenantOwned),
	table("workspaces", "app_recent_opens", TenantOwned),
	table("workspaces", "app_trials", TenantOwned),
	table("workspaces", "collection_rules", TenantOwned),
	table("workspaces", "collection_records", TenantOwned),
	table("workspaces", "collection_record_versions", TenantOwned),
	table("workspaces", "collection_unique_values", TenantOwned),
	table("workspaces", "conversations", TenantOwned),
	table("workspaces", "duties", TenantOwned),
	table("workspaces", "duty_ticks", TenantOwned),
	table("workspaces", "duty_triggers", TenantOwned),
	table("workspaces", "duty_events", TenantOwned),
	table("workspaces", "duty_bookings", TenantOwned),
	table("workspaces", "duty_script_versions", TenantOwned),
	table("workspaces", "duty_script_runs", TenantOwned),
	table("workspaces", "duty_deliveries", TenantOwned),
	table("workspaces", "duty_delayed_events", TenantOwned),
	table("workspaces", "duty_webhook_secret_deletions", TenantOwned),
	table("workspaces", "duty_plan_waits", TenantOwned),
	table("workspaces", "scratch_spaces", TenantOwned),
	table("workspaces", "scratch_space_heartbeats", TenantOwned),
	table("workspaces", "scratch_space_settings", TenantOwned),
	table("workspaces", "scratch_space_members", TenantOwned),
	table("workspaces", "messages", TenantOwned),
	table("workspaces", "message_file_versions", TenantOwned),
	table("workspaces", "task_dependencies", TenantOwned),
	table("workspaces", "task_plan_revisions", TenantOwned),
	table("workspaces", "tasks", TenantOwned),
	table("workspaces", "threads", TenantOwned),
	table("workspaces", "thread_queue_limits", TenantOwned),
	table(
		"workspaces",
		"workspace_deliverable_lineage_events",
		TenantOwned,
	),
];

#[cfg(test)]
mod tests;

pub mod node;
