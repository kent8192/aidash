use crate::database::classification::TABLES;
use reinhardt::db::migrations::Migration;
use std::path::Path;

#[path = "checks.rs"]
mod checks;
use checks::{
	assert_no_migration_writes_tenant_owned_rows,
	assert_policy_migrations_run_the_rendered_template, statements, tenant_owned,
	without_function_bodies,
};

/// Every Community migration as the Reinhardt filesystem source loads it.
async fn migrations() -> Vec<Migration> {
	checks::migrations(&Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations")).await
}

#[rstest::rstest]
#[tokio::test]
async fn every_policy_migration_runs_the_rendered_template() {
	// Arrange
	let migrations = migrations().await;
	// Act + Assert: every enforced table, and nothing else, has a policy migration.
	let policies = assert_policy_migrations_run_the_rendered_template(
		&migrations,
		&tenant_owned(TABLES),
		RETIRED,
		RENAMED,
	);
	assert!(policies > 0);
}

/// Tables dropped after their policy migration ran: by the compaction rebuild
/// (#850), with the operation-token External service route (#738), and with
/// the Research category (#987).
const RETIRED: &[&str] = &[
	"artifacts",
	"core_manifest_revisions",
	"core_retention_files",
	"core_retention_holds",
	"decision_states",
	"decision_outcomes",
	"generation_compaction_usage",
	"generation_summary_usage",
	"egress_budgets",
	"egress_sessions",
	"egress_scope_host_debits",
	// The Research category (#987, ADR 0138).
	"research_attempts",
	"research_fragments",
	"research_journal_results",
	"research_originals",
	"research_page_images",
	"research_revocations",
	"research_snapshots",
	"research_sources",
	"tenant_retention_rule_history",
	"tenant_retention_rules",
	// The Tenant Duty limits (#1012).
	"schedule_limits",
	// Reply threads and the Task to reply-thread map (#1008).
	"channel_threads",
	"core_task_sessions",
	// Pending event outbox absorbed into duty_events (#1656).
	"duty_pending_events",
	// Unconfirmed Node stops moved into the Subnode Journal (#1732, ADR 0218).
	"task_plan_node_stops",
	// The retired Built-in Memory engine (ADR 0241, ADR 0242).
	"memory_bank_decay",
	"memory_bank_policy_changes",
	"memory_bank_settings",
	"memory_candidate_reviews",
	"memory_candidates",
	"memory_dependencies",
	"memory_history",
	"memory_publications",
	"memory_purge_jobs",
	"memory_receipts",
	"memory_receiver_caches",
	"memory_remote_reads",
	"memory_run_read_gates",
	"memory_run_reads",
	"memory_tenant_scope",
	"memory_unit_origins",
	"memory_unit_retention",
	"memory_unit_run_origins",
	"memory_units",
];

/// Tables renamed after their policy migration ran: Schedules became Duties
/// (#1011), the Workspace became the Thread (#1008), and the Run became the
/// Task's execution record (#1009).
const RENAMED: &[(&str, &str)] = &[
	("schedules", "duties"),
	("schedule_ticks", "duty_ticks"),
	("workspaces", "threads"),
	("authorization_workspaces", "authorization_threads"),
	("runs", "task_executions"),
	("core_areas", "core_execution_scopes"),
];

/// Migration directions that wrote Tenant-owned rows before #264 enforced
/// their tables' policies. They run while no policy exists: forward before the
/// policy migration, and backward after its reversal.
const BEFORE_POLICIES: &[&str] = &[
	"identity.0020_tenancy_schema forward",
	"identity.0020_tenancy_schema backward",
];

/// Migration directions that write Tenant-owned rows under their policies
/// after opening Deployment Scope with `SET LOCAL aidash.scope`, because the
/// native migration executor has no scope API.
const IN_DEPLOYMENT_SCOPE: &[&str] = &[
	"execution.0089_remove_agent_cluster forward",
	"execution.0090_run_created_at forward",
	"execution.0141_remove_research forward",
	"execution.0148_threads forward",
	"execution.0150_task_executions backward",
	"execution.0150_task_executions forward",
	"execution.0153_area_queue_sleep forward",
	"execution.0190_retire_completion_gate forward",
	"execution.0192_node_drives forward",
	"execution.0198_unordered_run_bindings backward",
	"execution.0199_unpin_live_previews backward",
	"execution.0200_detach_run_area_bindings forward",
	"execution.0200_detach_run_area_bindings backward",
	"execution.0201_retire_area_holds forward",
	"execution.0250_invocation_unrecorded backward",
	"execution.0250_invocation_unrecorded forward",
	"execution.0303_context_journals forward",
	// The wake schedule of every existing Run is computed once (#2016).
	"execution.0331_activation_wake_schedule forward",
	// Recomputes affected rows after aligning cancelled FailureDelivery backoff (#2268).
	"execution.0336_cancelled_failure_delivery_backoff backward",
	"execution.0336_cancelled_failure_delivery_backoff forward",
	// The table's owner lifts FORCE for the statement, so the policy does not
	// apply while it numbers the checkpoints (#1731).
	"execution.0301_task_layer_state_machines backward",
	"execution.0301_task_layer_state_machines forward",
	// Every direction below opens a Deployment Scope before it writes.
	"execution.0326_settle_wait_state backward",
	"execution.0326_settle_wait_state forward",
	"execution.0328_blob_deletion_fencing forward",
	"knowledge.0088_retire_legacy_hindsight forward",
	"knowledge.0090_repair_retired_memory_provenance forward",
	"registry.0136_retire_memory_tools forward",
	"registry.0137_retire_memory_providers_and_normalization forward",
	"registry.0138_retire_exposure_budgets_and_unload backward",
	"registry.0138_retire_exposure_budgets_and_unload forward",
	"registry.0145_deferred_exposure forward",
	"workspaces.0146_scratch_space_heartbeats backward",
	"workspaces.0156_queue_limit_tombstones backward",
	// Folds heartbeat timestamps back into execution_task_pods/layers on rollback (#1920).
	"execution.0337_pod_heartbeats backward",
	"execution.0113_content_object_references backward",
	"execution.0113_content_object_references forward",
	"execution.0310_run_causes backward",
	"execution.0310_run_causes forward",
	"execution.0311_run_leases backward",
	"execution.0311_run_leases forward",
	"federation.0033_retire_artifact_reads forward",
	"federation.0034_completion_settlement_v2 forward",
	"identity.0067_scratch_member_policy forward",
	"identity.0080_schedule_member_policy forward",
	"identity.0082_remove_package_index_approvals forward",
	"identity.0083_data_protection_switches backward",
	"identity.0083_data_protection_switches forward",
	"identity.0085_remove_research_approvals forward",
	"identity.0098_duty_member_policy backward",
	"identity.0098_duty_member_policy forward",
	"identity.0110_threads forward",
	"identity.0111_thread_member_policy backward",
	"identity.0111_thread_member_policy forward",
	"identity.0113_budget_notice_delivery backward",
	"identity.0114_policy_revision_backfill forward",
	"identity.0119_model_approval_scope forward",
	"knowledge.0061_keyless_openai_compatible backward",
	"knowledge.0061_keyless_openai_compatible forward",
	"registry.0054_remove_agent_cluster forward",
	"registry.0070_remove_package_index_draft_bindings forward",
	"registry.0072_remove_agent_external_service_draft_bindings forward",
	"registry.0074_remove_research_providers forward",
	"registry.0083_keyless_openai_compatible backward",
	"registry.0083_keyless_openai_compatible forward",
	// #1210 backfills the required provider maximum on stored model rows while
	// the Marketplace fence is disabled, as 0054 and 0083 do.
	"registry.0106_reply_room backward",
	"registry.0106_reply_room forward",
	// Saved Topologies become one-Task Playbooks in every Tenant (#1497).
	"registry.0119_playbooks backward",
	"registry.0119_playbooks forward",
	"workspaces.0021_conversation_scratch_space forward",
	"workspaces.0024_workspace_scratch_space forward",
	"workspaces.0033_duty_checks backward",
	"workspaces.0033_duty_checks forward",
	"workspaces.0049_threads backward",
	"workspaces.0067_task_duty_start backward",
	"workspaces.0067_task_duty_start forward",
	"workspaces.0071_node_scratch_spaces forward",
	// The Card-number backfill runs in Deployment Scope for the same reason.
	"workspaces.0074_conducted_threads forward",
	"workspaces.0077_nested_threads forward",
	// The Root-failure timestamp backfill runs in Deployment Scope for the same reason.
	"workspaces.0083_thread_root_failed_at forward",
	"workspaces.0095_drop_unreadable_topologies forward",
	// A Thread's saved Topology reference becomes its Playbook record (#1497).
	"workspaces.0097_playbooks backward",
	"workspaces.0097_playbooks forward",
	// Durable event intake backfills existing rows, moves duty_pending_events, and reverses (#1656).
	"workspaces.0139_durable_event_intake forward",
	"workspaces.0140_durable_event_intake_checks backward",
	"workspaces.0140_durable_event_intake_checks forward",
];

#[rstest::rstest]
#[tokio::test]
async fn no_migration_writes_tenant_owned_rows_under_their_policy() {
	// Arrange
	let migrations = migrations().await;
	// Act + Assert: the scan finds the known writers, and only them.
	// A renamed table's history writes it under its former name.
	let mut owned = tenant_owned(TABLES);
	owned.extend(RENAMED.iter().map(|(former, _)| *former));
	assert_no_migration_writes_tenant_owned_rows(
		&migrations,
		&owned,
		&[BEFORE_POLICIES, IN_DEPLOYMENT_SCOPE].concat(),
	);
}

#[rstest::rstest]
#[tokio::test]
async fn function_bodies_are_removed_but_do_blocks_are_kept() {
	// Arrange: the policy functions' migration, whose bodies raise.
	let migrations = migrations().await;
	let functions = migrations
		.iter()
		.find(|migration| {
			(migration.app_label.as_str(), migration.name.as_str())
				== ("identity", "0028_tenancy_policy_functions")
		})
		.unwrap();
	let sql = statements(functions)
		.map(|(sql, _)| sql)
		.collect::<Vec<_>>()
		.join("\n");
	let block = "DO $x$ BEGIN DELETE FROM b; END $x$;";
	// Act
	let kept = without_function_bodies(&format!("{sql}\n{block}"));
	// Assert
	assert!(sql.contains("RAISE EXCEPTION"), "{sql}");
	assert!(
		kept.contains("CREATE FUNCTION public.aidash_scope_tenant()"),
		"{kept}"
	);
	assert!(!kept.contains("RAISE EXCEPTION"), "{kept}");
	assert!(kept.contains(block), "{kept}");
}
