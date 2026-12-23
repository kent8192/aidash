//! Explicit Node ownership (ADR 0083). A migration must classify every table.
//!
//! `Shared` means Tenant/Deployment-owned, never inferred from an incidental
//! Node address. `Recovery` retains exact recovery evidence and allocation accounting.
//! Roots and edges below are persistence contracts, not column-name discovery.
use crate::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Root {
	Thread,
	Run,
	ModelCall,
	Task,
	Area,
	Request,
	Bank,
	MemoryDocument,
	MemoryDistilledCandidate,
	MemoryFactSupersession,
	Unit,
	Entry,
	Grant,
	Admission,
	MemoryOperation,
	SemanticOperation,
	RemoteUsage,
	Observation,
	Message,
	Preview,
	LivePreview,
	Subnode,
	ScratchSpace,
	Record,
	Duty,
	Drive,
	DriveJob,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ownership {
	Shared,
	Recovery,
	Node(&'static str),
	Subject(&'static str),
	Link(&'static str, Root),
	/// Owned through either nullable link; each row sets at least one.
	Either(&'static str, Root, &'static str, Root),
	Areas,
	Records,
	Objects,
	Dispatches,
	SemanticJournals,
	Registrations,
	SourceReads,
	RemoteUsageRows,
	Finalizations,
	CascadeTasks,
	Approvals,
	Audit,
	Event,
}
use Ownership::*;
use Root::*;

/// Whether a Node purge deletes this table's rows of the Node.
pub fn erased(name: &str) -> bool {
	ownership(name).is_ok_and(|owner| !matches!(owner, Shared | Recovery | Audit | Objects))
}

/// Tenant-owned tables require an explicit decision. Canonical DeploymentWide
/// classification is itself proof that a reviewed table survives Node purge.
pub fn ownership(name: &str) -> Result<Ownership> {
	Ok(match name {
		"threads"
		| "task_executions"
		| "generation_requests"
		| "node_cancellation_jobs"
		| "authorization_catalog"
		| "catalog_approval_requests"
		| "node_registration_history"
		| "authorization_peer_mappings"
		| "authorization_peer_mapping_history"
		| "authorization_remote_admissions"
		| "authorization_remote_grants"
		| "federation_token_ids"
		| "subnode_journal_events"
		| "subnode_journal_items"
		| "subnode_journal_participants"
		| "subnodes"
		| "node_instructions"
		| "memory_documents"
		| "memory_fact_supersessions"
		| "memory_fact_undo_pins"
		| "memory_reconciliation_states"
		| "memory_learning_enrollments"
		| "scratch_spaces"
		| "egress_scope_state"
		| "egress_scope_daily"
		| "egress_scope_connections"
		| "egress_scope_events"
		| "egress_scope_refusals" => Node("node"),
		"workload_egress_credentials" => Either("space_id",ScratchSpace,"run_id",Run),
		"drives" => Node("node"),
		"execution_layer_captures" | "execution_layer_checkpoints" | "execution_layer_stint_ends" | "execution_task_layer_commands" | "execution_space_base_versions" | "execution_space_base_blobs" | "execution_task_layers" | "execution_task_pods" => Link("scratch_space_id", ScratchSpace),
		"drive_csv_keys" | "drive_entries" | "drive_versions" | "drive_trash" | "drive_jobs" | "drive_index_requests" => Link("drive_id", Drive),
		"drive_job_blobs" | "drive_job_staging" => Link("job_id", DriveJob),
		"drive_snapshot_pins" | "drive_read_dependencies" | "drive_run_reads" => Link("run_id", Run),
		"drive_passages" | "drive_index_files" | "embedding_attempts" => Shared,
		"drive_index_builds" | "drive_index_inputs" | "drive_index_parts" => Shared,
		"nodes" => Audit,
		"authorization_remote_terminal_receipts" | "cell_node_copies" | "cell_home_revisions" | "duty_webhook_secret_deletions" => Recovery,
		"node_registrations" => Registrations,
		"core_execution_scopes" => Areas,
		"core_records" => Records,
		"core_objects" => Objects,
		"task_dependencies" => CascadeTasks,
		"authorization_catalog_history" | "dashboard_administration_history" | "node_deletions" => {
			Audit
		}
		// Safety Stop audit outlives its Run and even its Tenant (ADR 0101).
		"run_safety_stops" => Audit,
		"authorization_credentials"
		| "oauth_connections"
		| "oauth_connection_refresh_claims"
		| "oauth_authorizations"
		| "site_signins"
		| "site_signin_claims"
		| "identity_approval_preferences"
		| "identity_approval_rules" => Subject("subject"),
		"registry_requests" | "core_requests" => Subject("principal"),
		"subnode_members" => Link("subnode_id", Subnode),
		"scratch_space_settings" | "scratch_space_members" | "scratch_space_heartbeats" => Link("space_id", ScratchSpace),
		"agent_plugin_data" => Link("scratch_space_id", ScratchSpace),
		"identity_thread_approval_modes" | "thread_queue_limits" => Link("thread_id", Thread),
		"card_heads" | "card_effects" | "conductor_request_ledgers" => Link("card_id", Thread),
		"approval_observations" | "approval_observation_population" => Approvals,
		"approval_observation_attempts" => Link("observation", Observation),
		"tasks"
		| "duties"
		| "duty_ticks"
		| "duty_triggers"
		| "duty_events"
		| "duty_bookings"
		| "task_plan_revisions"
		| "messages"
		| "conversations"
		| "channel_attachments"
		| "channel_message_context"
		| "authorization_threads"
		| "authorization_publications"
		| "semantic_image_ledgers"
		| "semantic_image_publications"
		| "semantic_indexes"
		| "semantic_entries"
		| "semantic_collections"
		| "semantic_history"
		| "semantic_vectors"
		| "memory_banks"
		| "memory_participants" => Link("thread_id", Thread),
		// Script versions, script runs and delivery records go with their Duty.
		"duty_script_versions" | "duty_script_runs" | "duty_deliveries" => {
			Link("duty_id", Duty)
		}
		"duty_delayed_events"
		| "collections"
		| "collection_rules"
		| "collection_records"
		| "collection_record_versions"
		| "collection_unique_values"
		| "script_tool_invocations"
		| "script_tool_agent_calls" => Node("node"),
		"app_notifications" => Subject("recipient"),
		"app_run_reads" => Link("run_id", Run),
		"app_read_audit" => Audit,
		"duty_plan_waits" => Either("thread_id", Thread, "duty_id", Duty),
		"core_operations" => Link("area_id", Area),
		"core_runs" | "egress_run_revocations" | "stints" => Link("run_id", Run),
		"model_calls" => Node("node"),
		"cache_diagnostics" | "cache_daily" | "inference_usage" => Either("run_id", Run, "model_call_id", ModelCall),
		"delegations"
		| "memory_task_participants"
		| "generation_remote_intents" => Link("task_id", Task),
		"authorization_task_origins"
		| "execution_task_layer_sources"
		| "execution_task_capacity_waits" => Link("task_id", Task),
		"url_intents"
		| "authorization_execution"
		| "authorization_run_reads"
		| "authorization_run_inputs"
		| "authorization_run_registry_reads"
		| "authorization_run_remote_reads"
		| "authorization_run_outputs"
		| "dashboard_execution_origins"
		| "run_provider_credentials"
		| "run_plan_connections"
		| "run_context_events"
		| "run_context_journals"
		| "run_activations"
		| "inference_progress"
		| "memory_closing_prefixes"
		| "memory_journal_proofs"
		| "memory_run_bindings"
		| "memory_document_reads"
 | "memory_run_reads"
		| "memory_run_read_gates"
		| "memory_receiver_caches"
		| "semantic_run_reads"
		| "context_compaction_attempts"
		| "decision_attempts"
		| "decision_evidence"
		| "generation_usage"
		| "human_requests"
	| "external_agent_exchanges"
	| "external_agent_aimd_signals"
		| "inference_attempts"
		| "invocations"
		| "run_inputs"
		| "run_leases"
		| "run_inbox_heads"
		| "run_interventions"
		| "card_intervention_requests"
		| "settle_requests"
		| "run_task_snapshots"
		| "subnode_operation_receipts" => Link("run_id", Run),
		"card_judge_requests" => Link("creator_run_id", Run),
		// The executing Node holds the Run and the Home the Task, so a settlement
		// is found by whichever of them is here.
		"execution_task_settlements" | "execution_external_effect_acknowledgements" => Either("run_id", Run, "task_id", Task),
		"workspace_deliverable_lineage_events" => Link("root_task_id", Task),
		"generation_budgets" => Link("request_id", Request),
		"generation_remote_usage" => RemoteUsageRows,
		"generation_embedding_usage" => Link("thread_id", Thread),
		"generation_history" => Link("request_id", Request),
		"generation_remote_finalizations" => Finalizations,
		"generation_remote_dispatches" => Dispatches,
		"authorization_remote_commands"
		| "remote_connection_calls"
		| "authorization_remote_execution"
		| "authorization_remote_outputs"
		| "authorization_remote_grant_reads"
		| "memory_remote_read_gates" => Link("grant_id", Grant),
		"memory_remote_document_reads" | "memory_remote_reads" => Link("grant_id", Grant),
		"semantic_remote_reads" => SourceReads,
		"semantic_remote_operations" => SemanticJournals,
		"semantic_remote_attempts" => Link("operation_id", SemanticOperation),
		"semantic_remote_receipts" => Link("run_id", Run),
		"semantic_points" => Link("entry_id", Entry),
		"memory_document_versions"
		| "memory_document_sources"
		| "memory_amendments"
		| "memory_distilled_candidates"
		| "memory_verified_counter_evidence" => Link("document_id", MemoryDocument),
		"memory_distilled_candidate_sources" => Link("candidate_id", MemoryDistilledCandidate),
		"memory_fact_supersession_sources" => Link("supersession_id", MemoryFactSupersession),
		// Canonical identities, grants and fences must survive removal of a target Node.
		"memory_synonyms"
		| "memory_dreaming_routes"
		| "memory_dreaming_usage"
		| "memory_sources"
		| "memory_sharing_grants"
		| "memory_revocation_fences" => Shared,
		"memory_bank_decay"
		| "memory_bank_settings"
		| "memory_units"
		| "memory_history"
		| "memory_unit_retention"
		| "memory_dependencies"
		| "memory_candidates"
		| "memory_receipts"
		| "memory_model_operations"
		| "memory_publications"
		| "memory_candidate_reviews"
		| "memory_purge_jobs"
		| "memory_engine_jobs"
		| "memory_bank_policy_changes" => Link("bank_id", Bank),
		"memory_unit_origins" | "memory_unit_run_origins" => Link("unit_id", Unit),
		"memory_model_attempts" => Link("operation_id", MemoryOperation),
		"remote_run_message_fences" => Link("task_id", Task),
		// Every Egress request names its Run; the operation it once named is
		// historical (#738).
		"egress_requests" => Link("run_id", Run),
		"core_blob_references" => Link("record_id", Record),
		"message_file_versions" => Link("message_id", Message),
		"core_previews" => Either("area_id", Area, "live_preview_id", LivePreview),
		"core_preview_tickets" | "core_preview_sessions" => Link("preview_id", Preview),
		"core_live_previews" => Link("run_id", Run),
		"events" => Event,
		"atomic_authority_attempts"
		| "atomic_coordinators"
		| "atomic_gate"
		| "atomic_history"
		| "atomic_participants"
		| "atomic_preflights"
		| "atomic_subjects"
		| "atomic_votes"
		| "deployment_key_rollovers"
		| "runner_allocation_journals" | "dependency_outages"
		| "external_agent_profiles" | "external_agent_profile_waits" => Recovery,
		"activation_quarantine"
		| "approval_observer_settings"
		| "core_quotas"
		| "core_capacity_limits"
		| "core_preview_limits"
		| "generation_policies"
		| "generation_policy_history"
		| "inbox"
		| "authorization_bundles"
		| "authorization_decision_counts"
		| "authorization_decisions"
		| "authorization_revisions"
		| "credential_store_keys"
		| "credential_store_resources"
		| "retired_secret_names"
		| "credential_store_versions"
		| "dashboard_identities"
		| "identity_restorations"
		| "dashboard_login_transactions"
		| "dashboard_logout_tokens"
		| "dashboard_mappings"
		| "bootstrap_deployment_administrator_reservations"
		| "dashboard_deployment_administrator_grants"
		| "deployment_administrator_tokens"
		| "dashboard_registration_requests"
		| "dashboard_sessions"
		| "demo_data_loads"
		| "demo_reservations"
		| "demo_tenants"
		| "desktop_handoffs"
		| "desktop_refresh_credentials"
		| "mcp_authorization_requests"
		| "mcp_refresh_credentials"
		| "mcp_sessions"
		| "cell_directory_cells"
		| "node_names"
		| "identity_tenant_approval_settings"
		| "personal_tenants"
		| "plan_authorizations"
		| "plan_connection_hosts"
		| "plan_connections"
		| "plan_connection_refresh_claims"
		| "oauth_clients"
		| "oauth_dynamic_clients"
		| "connection_scope_ceilings"
		| "provider_authorizations"
		| "provider_credential_bindings"
		| "provider_credentials"
		| "provider_credential_claims"
		| "tenant_invitations"
		| "tenant_secrets"
		| "tenant_secret_claims"
		| "tenant_deletions"
		| "tenants"
		| "memory_learning_discovery"
		| "memory_tenant_scope"
		| "semantic_vector_collections"
		| "marketplace_app_packages"
		| "marketplace_audiences"
		| "marketplace_consents"
		| "marketplace_installations"
		| "marketplace_plugin_recalls"
		| "marketplace_provenance"
		| "marketplace_requests"
		| "marketplace_revisions"
		| "marketplace_versions"
		| "agent_draft_registrations"
		| "agent_draft_shares"
		| "agent_drafts"
		| "agent_incident_events"
		| "agent_incidents"
		| "agent_knowledge_images"
		| "agent_knowledge_extractions"
		| "agent_knowledge_texts"
		| "subnode_limits"
		| "tenant_data_protection_history"
		| "tenant_data_protection"
		| "tenant_instructions"
		| "tenant_execution_settings"
		| "tenant_embedding_settings"
		// A Node's Budget stays until a person removes it, and spend stays with
		// the Tenant so purging a Node gives no money back (#1012); so does
		// the lineage that carves a created Node's spend out of its creator's.
		| "budgets"
		| "budget_notices"
		| "budget_spend"
		| "egress_usage_daily"
		| "budget_lineage"
		| "agent_knowledge"
		| "agent_plugin_copies"
		| "agent_test_limits"
		| "agent_test_profiles"
		| "agent_test_sessions"
		| "registry"
		| "registry_agent_model_refs"
		| "registry_agent_resource_refs"
		| "registry_memory_role_refs"
		| "reinhardt_migrations"
		| "billing_accounts"
		| "billing_attachment_consents"
		| "billing_attachments"
		| "billing_pod_usage"
		| "billing_storage_samples"
		| "billing_subscriptions"
		| "billing_coverage_periods"
		| "gcip_admissions"
		// Content blobs are deduplicated across the Tenant, so they have no Node:
		// a blob goes when no object, reference or upload names its digest.
		| "core_blobs"
		| "core_blob_uploads"
		// A deleting marker fences collection of a Tenant-wide digest (ADR 0255).
		| "core_blob_deletions"
		// A resumable upload belongs to the person who started it, not to a
		// Node, and expires on its own (ADR 0168).
		| "core_tus_uploads"
		| "core_tus_upload_parts"
		// Script tool dependency locks and example test receipts belong to the
		// Tenant's Registry definition version, not to any Node (#1657).
		| "script_tool_dependencies"
		| "script_tool_tests"
		// Tenant App serving versions, placements (node is nullable for Tenant
		// Placements), audit rows, pins, recent-open markers, and one person's
		// trials (#1658).
		| "app_serving_versions"
		| "app_placements"
		| "app_placement_changes"
		| "app_pins"
		| "app_recent_opens"
		| "app_trials" => Shared,
		_ => {
			// A reviewed build's canonical DeploymentWide classification itself
			// proves that this table has no Node owner. New Tenant-owned tables
			// still require an explicit decision above; unlisted catalog tables
			// never receive this fallback.
			if crate::bootstrap::build::current().tables().any(|table| {
				table.name == name && table.classification == super::Classification::DeploymentWide
			}) {
				Shared
			} else {
				return Err(Error::Conflict(format!(
					"Node purge has no ownership classification for table {name}"
				)));
			}
		}
	})
}

#[cfg(test)]
mod tests;
