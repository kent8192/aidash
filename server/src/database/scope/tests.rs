use super::*;
use aidash_application::tenancy::DeploymentScopeReason;
use std::path::{Path, PathBuf};

#[test]
fn every_scope_has_its_own_setting_value() {
	assert_eq!(
		scope_value(&TenancyScope::tenant("acme").unwrap()),
		"tenant"
	);
	assert_eq!(
		scope_value(&TenancyScope::Deployment(DeploymentScopeReason::Retention)),
		"deployment"
	);
	assert_eq!(scope_value(&TenancyScope::NoTenant), "none");
}

fn sources(directory: &Path, found: &mut Vec<PathBuf>) {
	for entry in std::fs::read_dir(directory).unwrap() {
		let path = entry.unwrap().path();
		if path.is_dir() {
			sources(&path, found);
		} else if path
			.extension()
			.is_some_and(|extension| extension == "rs" || extension == "sql")
		{
			found.push(path);
		}
	}
}

#[test]
fn fold_and_review_migrations_preserve_tenant_scope() {
	let forward = include_str!(
		"../../../migrations/execution/sql/forward/0341_fold_verification_and_completion_reviews.sql"
	);
	let backward = include_str!(
		"../../../migrations/execution/sql/backward/0341_fold_verification_and_completion_reviews.sql"
	);
	for table in [
		"execution_fold_verifications",
		"execution_completion_reviews",
	] {
		assert!(forward.contains(&format!(
			"ALTER TABLE public.{table} FORCE ROW LEVEL SECURITY;"
		)));
		assert!(forward.contains(&format!(
			"CREATE POLICY tenant_isolation ON public.{table} "
		)));
		assert!(backward.contains(&format!("DROP POLICY tenant_isolation ON public.{table};")));
	}
}

/// Only the code that opens transactions writes the scope settings, so no
/// statement can widen or switch a transaction's scope after it began.
#[test]
fn only_the_transaction_opener_writes_the_scope_settings() {
	let root = Path::new(env!("CARGO_MANIFEST_DIR"));
	let opener = root.join("src/database/scope.rs");
	let mut files = Vec::new();
	for directory in ["src", "migrations", "tests"] {
		if root.join(directory).is_dir() {
			sources(&root.join(directory), &mut files);
		}
	}
	let needles = [
		format!("{SCOPE_SETTING:?}"),
		format!("{TENANT_SETTING:?}"),
		format!("'{SCOPE_SETTING}'"),
		format!("'{TENANT_SETTING}'"),
	];
	let writers = files
		.iter()
		.filter(|path| **path != opener && !path.starts_with(root.join("src/database/scope")))
		.filter(|path| {
			let text = std::fs::read_to_string(path).unwrap();
			text.lines().any(|line| {
				line.contains("set_config") && needles.iter().any(|needle| line.contains(needle))
			}) || needles[..2]
				.iter()
				.any(|needle| text.contains(needle.as_str()))
		})
		.collect::<Vec<_>>();
	assert!(writers.is_empty(), "{writers:?}");
	// These owner-only atomic migrations open their Deployment Scope before
	// touching rows. No other SQL asset may change it later in a transaction.
	let mut migration_openers = files
		.iter()
		.filter(|path| path.extension().is_some_and(|extension| extension == "sql"))
		.filter(|path| {
			std::fs::read_to_string(path)
				.unwrap()
				.contains("SET LOCAL aidash.scope")
		})
		.map(|path| {
			path.strip_prefix(root)
				.unwrap()
				.to_string_lossy()
				.into_owned()
		})
		.collect::<Vec<_>>();
	migration_openers.sort();
	assert_eq!(
		migration_openers,
		[
			"migrations/execution/sql/backward/0113_content_object_references_triggers.sql",
			"migrations/execution/sql/backward/0150_execution_events.sql",
			"migrations/execution/sql/backward/0196_drive_tool_contract.sql",
			"migrations/execution/sql/backward/0198_unordered_run_bindings.sql",
			"migrations/execution/sql/backward/0199_unpin_live_previews.sql",
			"migrations/execution/sql/backward/0200_detach_run_area_bindings.sql",
			"migrations/execution/sql/backward/0204_drive_copy_contract.sql",
			"migrations/execution/sql/backward/0250_invocation_unrecorded.sql",
			"migrations/execution/sql/backward/0303_provider_usage.sql",
			"migrations/execution/sql/backward/0310_run_causes_backfill.sql",
			"migrations/execution/sql/backward/0311_run_leases.sql",
			"migrations/execution/sql/backward/0316_card_effects.sql",
			"migrations/execution/sql/backward/0317_run_interventions.sql",
			"migrations/execution/sql/backward/0326_settle_wait_state.sql",
			"migrations/execution/sql/backward/0327_conductor_request_ledgers.sql",
			"migrations/execution/sql/backward/0332_card_judge_requests.sql",
			"migrations/execution/sql/backward/0336_cancelled_failure_delivery_backoff.sql",
			"migrations/execution/sql/backward/0337_pod_heartbeats.sql",
			"migrations/execution/sql/forward/0089_remove_agent_cluster.sql",
			"migrations/execution/sql/forward/0090_run_created_at.sql",
			"migrations/execution/sql/forward/0113_content_object_references_legacy.sql",
			"migrations/execution/sql/forward/0141_remove_research_records.sql",
			"migrations/execution/sql/forward/0148_duplicate_areas.sql",
			"migrations/execution/sql/forward/0150_execution_events.sql",
			"migrations/execution/sql/forward/0153_area_queue_sleep_backfill.sql",
			"migrations/execution/sql/forward/0190_goal_backfill.sql",
			"migrations/execution/sql/forward/0192_node_drives.sql",
			"migrations/execution/sql/forward/0200_detach_run_area_bindings.sql",
			"migrations/execution/sql/forward/0201_retire_area_manifests.sql",
			"migrations/execution/sql/forward/0250_invocation_unrecorded.sql",
			"migrations/execution/sql/forward/0274_execution_cell_keys.sql",
			"migrations/execution/sql/forward/0296_tenant_references.sql",
			"migrations/execution/sql/forward/0303_journal_backfill.sql",
			"migrations/execution/sql/forward/0310_run_causes_backfill.sql",
			"migrations/execution/sql/forward/0311_run_leases.sql",
			"migrations/execution/sql/forward/0316_card_effects.sql",
			"migrations/execution/sql/forward/0317_run_interventions.sql",
			"migrations/execution/sql/forward/0326_settle_wait_state.sql",
			"migrations/execution/sql/forward/0327_conductor_request_ledgers.sql",
			"migrations/execution/sql/forward/0328_blob_deletion_fencing.sql",
			"migrations/execution/sql/forward/0331_activation_wake_schedule.sql",
			"migrations/execution/sql/forward/0332_card_judge_requests.sql",
			"migrations/execution/sql/forward/0336_cancelled_failure_delivery_backoff.sql",
			"migrations/federation/sql/forward/0033_retire_artifact_reads.sql",
			"migrations/federation/sql/forward/0034_completion_settlement_v2.sql",
			"migrations/identity/sql/backward/0083_data_protection_switches.sql",
			"migrations/identity/sql/backward/0098_duty_member_policy.sql",
			"migrations/identity/sql/backward/0111_thread_member_policy.sql",
			"migrations/identity/sql/backward/0113_budget_notice_delivery.sql",
			"migrations/identity/sql/forward/0067_scratch_member_policy.sql",
			"migrations/identity/sql/forward/0080_schedule_member_policy.sql",
			"migrations/identity/sql/forward/0082_remove_package_index_approvals.sql",
			"migrations/identity/sql/forward/0083_data_protection_switches.sql",
			"migrations/identity/sql/forward/0085_remove_research_approvals.sql",
			"migrations/identity/sql/forward/0098_duty_member_policy.sql",
			"migrations/identity/sql/forward/0110_reply_thread_modes.sql",
			"migrations/identity/sql/forward/0111_thread_member_policy.sql",
			"migrations/identity/sql/forward/0114_policy_revision_backfill.sql",
			"migrations/identity/sql/forward/0119_model_approval_scope.sql",
			"migrations/knowledge/sql/backward/0061_keyless_openai_compatible.sql",
			"migrations/knowledge/sql/forward/0061_keyless_openai_compatible.sql",
			"migrations/knowledge/sql/forward/0088_retire_legacy_hindsight.sql",
			"migrations/knowledge/sql/forward/0090_repair_retired_memory_provenance.sql",
			"migrations/registry/sql/backward/0083_keyless_openai_compatible.sql",
			"migrations/registry/sql/backward/0096_model_config_keys.sql",
			"migrations/registry/sql/backward/0106_reply_room_model_config.sql",
			"migrations/registry/sql/backward/0109_model_compaction_threshold.sql",
			// Saved Topologies become one-Task Playbooks in every Tenant, and back.
			"migrations/registry/sql/backward/0119_playbooks.sql",
			"migrations/registry/sql/backward/0121_playbook_tools.sql",
			"migrations/registry/sql/backward/0122_model_image_cap.sql",
			"migrations/registry/sql/backward/0123_playbook_draft_tool.sql",
			"migrations/registry/sql/backward/0124_event_emit_tools.sql",
			"migrations/registry/sql/backward/0126_queue_wave_read.sql",
			"migrations/registry/sql/backward/0129_internal_preinstalled_tools.sql",
			"migrations/registry/sql/backward/0129_keyless_output.sql",
			"migrations/registry/sql/backward/0129_queue_resume_tool.sql",
			"migrations/registry/sql/backward/0130_collection_tools.sql",
			"migrations/registry/sql/backward/0133_conductor_decision_tools.sql",
			"migrations/registry/sql/backward/0134_request_reply.sql",
			"migrations/registry/sql/backward/0138_retire_exposure_budgets_and_unload.sql",
			"migrations/registry/sql/backward/0139_prompt_cache_ttl.sql",
			"migrations/registry/sql/backward/0140_script_tools_descriptor.sql",
			"migrations/registry/sql/backward/0144_model_family.sql",
			"migrations/registry/sql/backward/0146_app_kind_and_tools.sql",
			"migrations/registry/sql/forward/0054_remove_agent_cluster.sql",
			"migrations/registry/sql/forward/0055_remove_structured_harness_contracts.sql",
			"migrations/registry/sql/forward/0070_remove_package_index_draft_bindings.sql",
			"migrations/registry/sql/forward/0072_remove_agent_external_service_draft_bindings.sql",
			"migrations/registry/sql/forward/0074_remove_research_providers.sql",
			"migrations/registry/sql/forward/0083_keyless_openai_compatible.sql",
			"migrations/registry/sql/forward/0098_prune_definition_fields.sql",
			"migrations/registry/sql/forward/0099_thread_target_kinds.sql",
			"migrations/registry/sql/forward/0106_reply_room_model_config.sql",
			"migrations/registry/sql/forward/0119_playbooks.sql",
			"migrations/registry/sql/forward/0132_accepted_inputs_query_policy.sql",
			"migrations/registry/sql/forward/0136_retire_memory_tools.sql",
			"migrations/registry/sql/forward/0137_retire_memory_providers_and_normalization.sql",
			"migrations/registry/sql/forward/0138_retire_exposure_budgets_and_unload.sql",
			"migrations/registry/sql/forward/0145_deferred_exposure.sql",
			"migrations/workspaces/sql/backward/0033_duty_halts.sql",
			"migrations/workspaces/sql/backward/0049_workspace_goal.sql",
			"migrations/workspaces/sql/backward/0067_task_duty_start.sql",
			// Every Thread's saved Topology reference becomes its Playbook record, and back.
			"migrations/workspaces/sql/backward/0097_playbooks.sql",
			"migrations/workspaces/sql/backward/0140_durable_event_intake_move.sql",
			"migrations/workspaces/sql/backward/0146_scratch_space_heartbeats.sql",
			"migrations/workspaces/sql/backward/0155_deliverable_lineage_taint_preflight.sql",
			// Reversal drops every Tenant's cleared queue caps.
			"migrations/workspaces/sql/backward/0156_queue_limit_tombstones.sql",
			"migrations/workspaces/sql/forward/0021_conversation_scratch_space.sql",
			"migrations/workspaces/sql/forward/0024_workspace_scratch_space.sql",
			"migrations/workspaces/sql/forward/0033_duty_halts.sql",
			"migrations/workspaces/sql/forward/0067_task_duty_start.sql",
			"migrations/workspaces/sql/forward/0071_node_scratch_spaces.sql",
			// The Card-number backfill ranks and writes every Tenant's Threads
			// and Nodes; it opens Deployment Scope in one atomic migration.
			"migrations/workspaces/sql/forward/0074_card_number_backfill.sql",
			// Nested Threads take their parent Card's owner and state in one pass.
			"migrations/workspaces/sql/forward/0077_existing_card_links.sql",
			// The Root-failure backfill reads every Tenant's failed conducted
			// Threads and opens Deployment Scope for the same reason.
			"migrations/workspaces/sql/forward/0083_root_failed_at_backfill.sql",
			// Unreadable Topology documents are dropped in every Tenant at once.
			"migrations/workspaces/sql/forward/0095_drop_unreadable_topologies.sql",
			"migrations/workspaces/sql/forward/0097_playbooks.sql",
			"migrations/workspaces/sql/forward/0139_durable_event_intake_backfill.sql",
			"migrations/workspaces/sql/forward/0140_durable_event_intake_move.sql",
			"migrations/workspaces/sql/forward/0141_tenant_references.sql",
			"migrations/workspaces/sql/forward/0146_scratch_space_heartbeats.sql",
		]
	);
	for path in migration_openers {
		let text = std::fs::read_to_string(root.join(path)).unwrap();
		assert_eq!(text.matches("SET LOCAL aidash.scope").count(), 1);
		let first = text
			.lines()
			.find(|line| !line.trim().is_empty() && !line.trim_start().starts_with("--"))
			.unwrap();
		assert_eq!(first, "SET LOCAL aidash.scope = 'deployment';");
	}
}
