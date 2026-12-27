//! Fresh-schema verification for the native Reinhardt migration command.
#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
#[path = "support/deployment.rs"]
mod deployment;
#[path = "gateway_row_locks.rs"]
mod gateway_row_locks;
#[path = "support/moved_channel.rs"]
mod moved_channel;
#[path = "../../../database/policy/assets.rs"]
mod policy_assets;
#[path = "support/settings.rs"]
mod settings;
use aidash_server::apps::workspaces::models::Thread;
use deployment::{deployment_command, deployment_command_excluding};
use reinhardt::db::backends::DatabaseConnection as BackendConnection;
use reinhardt::db::migrations::{
	DatabaseMigrationExecutor, DatabaseMigrationRecorder, FilesystemSource, Migration,
	MigrationPlan, MigrationSource, SqlDialect, build_state_from_files,
};
use reinhardt::db::orm::Model;
use reinhardt::db::orm::connection::DatabaseConnectionLease;
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use reinhardt::test::fixtures::temp_dir;
#[path = "support/postgres.rs"]
mod postgres;
use postgres::postgres_container;

use rstest::{fixture, rstest};
use serde_json::{Value, json};
use sqlx::PgPool;
use std::{
	collections::{BTreeMap, BTreeSet},
	fs::File,
	path::PathBuf,
	process::Stdio,
	time::Duration,
};
use tempfile::TempDir;
use uuid::Uuid;

/// Issue #243's migrations and the registry migrations that depend on them.
/// Historical rollback tests run on the history before them, because reversing
/// an earlier migration from the current head would reach objects those
/// migrations removed or replaced. A later registry migration left out of this
/// list loses its dependency in that history and can run before registry/0001.
const TENANT_REGISTRY_MIGRATIONS: &[(&str, &str)] = &[
	("registry", "0026_remove_legacy_installations"),
	("registry", "0027_remove_legacy_installations_state"),
	("registry", "0028_tool_transport_secrets"),
	("registry", "0029_completion_policy"),
	("registry", "0030_plan_connection_models"),
	("registry", "0031_model_request_estimator"),
	("registry", "0032_degraded_context"),
	("registry", "0033_row_level_security"),
	("registry", "0034_research_view"),
	("registry", "0035_decider_kind"),
	("registry", "0036_decider_kind_state"),
	("registry", "0037_tenant_owned_row_level_security"),
	("registry", "0038_agent_plugin_copies"),
	("registry", "0039_agent_plugin_copies_state"),
	("registry", "0040_agent_plugin_copies_row_level_security"),
	("registry", "0041_agent_plugins_definition"),
	("registry", "0042_external_services"),
	("registry", "0043_external_services_state"),
	("registry", "0044_foreign_key_relations_state"),
	("registry", "0045_context_sources"),
	("registry", "0045_agent_plugin_settings"),
	("registry", "0045_projection_measurement_config"),
	("registry", "0046_context_projection_merge"),
	("registry", "0046_merge_agent_plugin_and_projection"),
	("registry", "0046_marketplace_recalls"),
	("registry", "0047_marketplace_recall_constraints"),
	("registry", "0048_context_marketplace_merge"),
	("registry", "0048_plugin_marketplace_merge"),
	("registry", "0049_plugin_context_merge"),
	("registry", "0050_harness_contract"),
	("registry", "0051_harness_plugin_merge"),
	("registry", "0052_harness_contract_structured3"),
	("registry", "0053_connection_request"),
	("registry", "0054_remove_agent_cluster"),
	("registry", "0061_provider_tools"),
	("registry", "0062_provider_warning_tools"),
	("registry", "0063_reference_set_limit"),
	("registry", "0064_journal_tools"),
	("registry", "0065_agent_default_removals"),
	("registry", "0066_native_context_recovery"),
	("registry", "0067_optional_memory_roles"),
	("registry", "0068_reject_new_compaction_deciders"),
	("registry", "0069_schedule_tools"),
	("registry", "0070_remove_package_index_draft_bindings"),
	("registry", "0071_execution_pod_tools"),
	(
		"registry",
		"0072_remove_agent_external_service_draft_bindings",
	),
	("registry", "0073_agent_plugin_server_secrets"),
	("registry", "0074_remove_research_providers"),
	("registry", "0075_harness_contract_structured4"),
	("registry", "0076_delete_subnode_tool"),
	("registry", "0077_tool_parallelism_64"),
	("registry", "0078_duty_tools"),
	("registry", "0079_workbench_input_bytes"),
	("registry", "0080_node_tools"),
	("registry", "0060_subnode_provider"),
	("registry", "0055_remove_structured_harness_contracts"),
	("registry", "0056_attachment_tools"),
	("execution", "0089_remove_agent_cluster"),
	("execution", "0097_provider_tool_usage"),
	("execution", "0098_provider_container"),
	("execution", "0094_subnodes"),
	("execution", "0095_subnodes_row_level_security"),
	("execution", "0096_subnodes_state"),
	("execution", "0090_run_created_at"),
	("execution", "0091_bounded_read_indexes"),
	("execution", "0099_runner_allocation_journals"),
	("execution", "0100_node_cancellation_jobs"),
	("execution", "0101_node_cancellation_jobs_state"),
	(
		"execution",
		"0102_node_cancellation_jobs_row_level_security",
	),
	("execution", "0103_session_area_lifetime"),
	("execution", "0104_session_area_lifetime_state"),
	("execution", "0105_node_lifetime_merge"),
	("execution", "0106_node_research_merge"),
	("execution", "0107_node_plugin_merge"),
	("execution", "0108_node_preview_merge"),
	("execution", "0092_reference_embedding_usage"),
	("execution", "0093_reference_embedding_usage_state"),
	("registry", "0057_embedding_inputs"),
	("registry", "0058_reference_images"),
	("registry", "0059_reference_image_byte_state"),
	("execution", "0109_scope_egress"),
	("execution", "0110_scope_egress_row_level_security"),
	("execution", "0111_scope_egress_state"),
	("execution", "0112_content_blobs"),
	("execution", "0113_content_object_references"),
	("execution", "0114_content_object_state"),
	("execution", "0115_blob_reservations"),
	("execution", "0116_blob_reservations_state"),
	("execution", "0117_blob_receipt_references"),
	("execution", "0118_blob_uploads"),
	("execution", "0119_egress_request_times"),
	("execution", "0120_event_waits"),
	("execution", "0121_invocation_refused"),
	("execution", "0122_invocation_refused_state"),
	("execution", "0123_remove_compaction_decision_storage"),
	("execution", "0124_remove_compaction_decision_storage_state"),
	("execution", "0125_remove_generated_compaction"),
	("execution", "0126_remove_generated_compaction_state"),
	("execution", "0127_remove_generated_summary"),
	("execution", "0128_remove_generated_summary_state"),
	("execution", "0129_host_connection_limits"),
	("execution", "0130_scope_refusals"),
	("execution", "0131_scope_refusals_state"),
	("execution", "0132_generation_scheduled"),
	("execution", "0133_egress_run_revocations"),
	("execution", "0134_egress_run_revocations_rls"),
	("execution", "0135_agent_plugin_data"),
	("execution", "0136_agent_plugin_data_rls"),
	("execution", "0137_agent_plugin_data_state"),
	("execution", "0138_remove_legacy_egress_tokens"),
	("execution", "0139_remove_legacy_egress_tokens_state"),
	("execution", "0140_live_preview_unconfirmed"),
	("execution", "0141_remove_research"),
	("execution", "0142_remove_research_state"),
	("execution", "0143_subnode_caps_removed"),
	("execution", "0144_subnode_caps_removed_state"),
	("execution", "0145_stints"),
	("execution", "0146_stints_row_level_security"),
	("execution", "0147_unscheduled_generations"),
	("marketplace", "0008_remove_compatibility_gate"),
	("marketplace", "0009_remove_compatibility_gate_state"),
	("marketplace", "0010_row_level_security"),
	("marketplace", "0011_tenant_owned_row_level_security"),
	("marketplace", "0012_model_relations"),
	("marketplace", "0012_playbook_recalls"),
	("marketplace", "0013_merge_topology_and_model_relations"),
	("workspaces", "0049_threads"),
	("workspaces", "0050_threads_state"),
	("workspaces", "0060_duty_template"),
	("workspaces", "0061_duty_template_check"),
	("workspaces", "0062_task_duty_script"),
	("workspaces", "0063_duty_deliveries"),
	("workspaces", "0064_duty_deliveries_row_level_security"),
	("workspaces", "0065_duty_pending_events"),
	("workspaces", "0066_deleted_duty_flow_ancestry"),
	("workspaces", "0067_task_duty_start"),
	("workspaces", "0068_task_models"),
	("workspaces", "0071_node_scratch_spaces"),
	("workspaces", "0072_default_scratch_index"),
	("workspaces", "0073_thread_scratch_wipes"),
	("workspaces", "0074_conducted_threads"),
	("workspaces", "0075_thread_card_number_index"),
	("workspaces", "0076_thread_topology"),
	("workspaces", "0077_nested_threads"),
	("workspaces", "0078_saved_topology"),
	("workspaces", "0079_duty_topology"),
	("workspaces", "0080_duty_team_choice"),
	("workspaces", "0081_node_handoffs"),
	("workspaces", "0082_nested_threads_state"),
	("workspaces", "0083_thread_root_failed_at"),
	("workspaces", "0084_duty_scratch_space"),
	("workspaces", "0085_conducted_task_plan"),
	("workspaces", "0086_duty_plan_waits"),
	("workspaces", "0087_task_plan_revisions"),
	("workspaces", "0088_node_handoff_cards"),
	("workspaces", "0089_task_plan_node_stops"),
	("workspaces", "0090_nested_task_plan_threads"),
	("workspaces", "0091_thread_queue_limits"),
	("workspaces", "0092_thread_queue_limits_row_level_security"),
	("workspaces", "0093_duty_scratch_space_halt"),
	("workspaces", "0094_task_work_queue_item"),
	("workspaces", "0095_drop_unreadable_topologies"),
	("workspaces", "0096_external_agent_findings_requirements"),
	("workspaces", "0097_playbooks"),
	("workspaces", "0098_duty_playbook_halt"),
	("workspaces", "0136_webhook_secret_version"),
	("workspaces", "0137_merge_webhook_secrets_and_findings"),
	("workspaces", "0138_webhook_secret_deletions"),
	("workspaces", "0139_durable_event_intake"),
	("workspaces", "0140_durable_event_intake_checks"),
	("workspaces", "0141_tenant_references"),
	("workspaces", "0074_task_outcome"),
	("workspaces", "0075_model_relations"),
	("workspaces", "0076_task_directive_requirements"),
	("workspaces", "0142_merge_topology_and_model_relations"),
	(
		"workspaces",
		"0143_merge_topology_and_task_directive_requirements",
	),
	("workspaces", "0144_thread_card_relation"),
	("workspaces", "0145_drop_task_plan_node_stops"),
	("workspaces", "0146_scratch_space_heartbeats"),
	("workspaces", "0147_collections"),
	("workspaces", "0148_collections_row_level_security"),
	("workspaces", "0149_collections_state"),
	("workspaces", "0150_app_aidash_data"),
	("workspaces", "0151_app_aidash_data_row_level_security"),
	("workspaces", "0152_app_aidash_data_state"),
	("workspaces", "0153_merge_heartbeats_and_app_data"),
	("workspaces", "0154_task_abandoned_by_run"),
	("workspaces", "0155_deliverable_lineage_taint"),
	("workspaces", "0156_queue_limit_tombstones"),
	("workspaces", "0157_task_updated_at"),
	("execution", "0148_threads"),
	("execution", "0149_threads_state"),
	("execution", "0150_task_executions"),
	("execution", "0151_task_executions_state"),
	("execution", "0152_stint_leases"),
	("execution", "0153_area_queue_sleep"),
	("execution", "0154_worker_stints"),
	("execution", "0155_model_calls"),
	("execution", "0156_model_call_state"),
	("execution", "0157_stdio_session_recheck"),
	("execution", "0160_stdio_session_model_state"),
	("execution", "0161_generation_subnode_cleanup"),
	("execution", "0162_scope_host_debits"),
	("execution", "0163_scope_host_debit_state"),
	("execution", "0164_model_call_recovery"),
	("execution", "0165_background_time_limit"),
	("execution", "0166_scope_connection_debits"),
	("execution", "0167_activation_stream_position"),
	("execution", "0168_activation_stream_model_state"),
	("execution", "0169_auxiliary_dispatch_deployment"),
	("execution", "0170_setting_requests"),
	("execution", "0171_setting_requests_state"),
	("execution", "0172_artifact_file_retention"),
	("execution", "0185_handover_previews"),
	("execution", "0186_handover_previews_state"),
	("execution", "0187_plugin_data_file_count"),
	("execution", "0197_unorder_runs"),
	("execution", "0198_unordered_run_bindings"),
	("execution", "0199_unpin_live_previews"),
	("execution", "0200_detach_run_area_bindings"),
	("execution", "0201_retire_area_holds"),
	("execution", "0202_tus_uploads"),
	("execution", "0203_tus_upload_model_state"),
	("execution", "0204_drive_copy_contract"),
	("execution", "0205_capacity_limits"),
	("execution", "0206_capacity_limits_state"),
	("execution", "0207_dependency_outages"),
	("execution", "0208_dependency_outages_state"),
	("execution", "0220_drive_read_dependencies"),
	("execution", "0221_drive_read_dependencies_state"),
	("execution", "0225_task_execution_pods"),
	("execution", "0226_task_execution_pod_state"),
	("execution", "0235_task_layer_fold"),
	("execution", "0236_task_layer_fold_state"),
	("execution", "0237_completion_fold_leftovers"),
	("execution", "0238_completion_fold_leftovers_state"),
	("execution", "0209_reopen_judge"),
	("execution", "0210_conducted_members"),
	("execution", "0211_question_recipient"),
	("execution", "0212_conducted_members_state"),
	("execution", "0213_addressed_question_run_scope"),
	("execution", "0239_merge_topology_and_task_layers"),
	("execution", "0239_completion_attachment_limits"),
	("execution", "0240_generation_actual_usage"),
	("execution", "0241_generation_actual_usage_state"),
	("execution", "0242_external_agent_history"),
	("execution", "0243_external_agent_history_state"),
	("execution", "0244_external_agent_sign_in"),
	("execution", "0245_external_agent_sign_in_state"),
	("execution", "0246_model_relations"),
	("execution", "0246_merge_topology_and_actual_usage"),
	("execution", "0247_task_layer_sources"),
	("execution", "0248_task_layer_release"),
	("execution", "0249_task_capacity_waits"),
	("execution", "0250_invocation_unrecorded"),
	("execution", "0251_invocation_unrecorded_state"),
	("execution", "0252_task_layer_unsaved"),
	("execution", "0253_inference_attempt_throttle"),
	("execution", "0254_task_pod_reservation"),
	("execution", "0255_task_capacity_wait_kind"),
	("execution", "0256_subnode_journal"),
	("execution", "0274_execution_cell_keys"),
	("execution", "0275_merge_subnode_journal_and_cells"),
	("execution", "0284_workload_egress_credentials"),
	("execution", "0285_gateway_row_locks"),
	("execution", "0286_merge_collaboration_execution_heads"),
	("execution", "0287_subnode_journal_index_state"),
	("execution", "0288_subnode_journal_primary_key_state"),
	("execution", "0289_journal_and_egress_constraint_state"),
	("execution", "0290_remote_preview_read_locks"),
	("execution", "0291_journal_tenant_roots"),
	("execution", "0292_egress_service_version"),
	("execution", "0293_egress_attachment_deadline"),
	("execution", "0294_task_layer_captures"),
	("execution", "0295_task_layer_captures_state"),
	("execution", "0296_tenant_references"),
	("execution", "0297_task_layer_storage"),
	("execution", "0298_merge_topology_and_model_relations"),
	("execution", "0299_task_layer_preservation_blocked"),
	("execution", "0247_external_agent_exchange_tenant"),
	("execution", "0300_merge_topology_and_external_agent_tenant"),
	("execution", "0301_layer_capture_relation"),
	("execution", "0302_egress_credential_relations"),
	("execution", "0303_provider_usage"),
	("execution", "0304_provider_usage_state"),
	("execution", "0303_context_journals"),
	("execution", "0303_task_pod_base_update"),
	("execution", "0304_context_journals_state"),
	("execution", "0301_task_layer_state_machines"),
	("execution", "0302_task_layer_state_machines_state"),
	("execution", "0303_task_layer_copy_and_fold"),
	("execution", "0304_task_layer_copy_and_fold_state"),
	("execution", "0305_event_publication"),
	("execution", "0306_upload_transfer_leases"),
	("execution", "0307_placement_wait_indexes"),
	("execution", "0308_placement_wait_fence"),
	("execution", "0303_cache_diagnostics"),
	("execution", "0304_cache_retention"),
	("execution", "0309_merge_placement_and_cache"),
	("execution", "0310_ask_delivery"),
	("execution", "0310_merge_placement_and_journals"),
	("execution", "0310_merge_task_pod_base_update"),
	("execution", "0310_run_causes"),
	("execution", "0311_run_leases"),
	("execution", "0312_run_inbox_heads"),
	("execution", "0313_card_heads"),
	("execution", "0314_settle_requests"),
	("execution", "0315_trigger_locks"),
	("execution", "0316_card_effects"),
	("execution", "0317_run_interventions"),
	("execution", "0318_merge_runner_and_card_writer"),
	("execution", "0319_merge_interventions_and_runner"),
	("execution", "0320_merge_ask_delivery"),
	("execution", "0321_merge_context_journals"),
	("execution", "0322_merge_provider_usage"),
	("execution", "0323_task_settlements"),
	("execution", "0324_external_agent_profile_holds"),
	("execution", "0325_external_agent_profile_holds_state"),
	("execution", "0326_settle_wait_state"),
	("execution", "0327_conductor_request_ledgers"),
	("execution", "0328_blob_deletion_fencing"),
	("execution", "0329_checkpoint_trees"),
	("execution", "0330_checkpoint_trees_state"),
	("execution", "0331_activation_wake_schedule"),
	("execution", "0332_card_judge_requests"),
	("execution", "0333_drive_job_staging"),
	("execution", "0334_drive_job_staging_state"),
	("execution", "0335_journal_maintenance"),
	("execution", "0336_cancelled_failure_delivery_backoff"),
	("execution", "0337_pod_heartbeats"),
	("execution", "0338_staging_claims"),
	("execution", "0339_pinned_definition_locks"),
	("identity", "0110_threads"),
	("identity", "0111_thread_member_policy"),
	("identity", "0112_budget_lineage"),
	("identity", "0113_budget_notice_delivery"),
	("identity", "0114_policy_revision_backfill"),
	("identity", "0115_suspension_resume_refusal"),
	("identity", "0118_mcp_client_sign_in"),
	("identity", "0119_model_approval_scope"),
	("identity", "0120_oauth_client_provider"),
	("identity", "0124_site_signins"),
	("identity", "0125_site_signins_rls"),
	("identity", "0126_site_signins_state"),
	("identity", "0127_tenant_embedding_settings"),
	("identity", "0128_tenant_embedding_settings_rls"),
	("identity", "0129_tenant_embedding_settings_guard"),
	("knowledge", "0058_threads"),
	("knowledge", "0059_threads_state"),
	("knowledge", "0060_engine_job_error_detail"),
	("knowledge", "0061_keyless_openai_compatible"),
	("knowledge", "0062_thread_index_fallback"),
	("knowledge", "0063_deletion_marks"),
	("knowledge", "0064_memory_read_source_lifetime"),
	("federation", "0030_threads"),
	("federation", "0031_transaction_parts"),
	("federation", "0032_transaction_parts_state"),
	("registry", "0081_thread_tools"),
	("registry", "0082_thread_source_scope"),
	("registry", "0083_keyless_openai_compatible"),
	("registry", "0084_optional_agent_model"),
	("registry", "0084_setting_request_descriptor"),
	("registry", "0085_configurator_tools"),
	("registry", "0086_configurator_review_tool"),
	("registry", "0087_configurator_scratch_tool"),
	("registry", "0095_browser_tools"),
	("registry", "0096_model_config_keys"),
	("registry", "0097_remove_plugin_and_completion_limits"),
	("registry", "0098_prune_definition_fields"),
	("registry", "0099_thread_target_kinds"),
	("registry", "0100_registry_kind_check"),
	("registry", "0101_registry_kind_state"),
	("registry", "0102_thread_target_kind_state"),
	("registry", "0103_reference_document_texts"),
	("registry", "0104_reference_document_text_state"),
	("registry", "0105_task_outcome_tool"),
	("registry", "0106_reply_room"),
	("registry", "0107_reply_room_state"),
	("registry", "0105_conductor_tools"),
	("registry", "0106_saved_topologies"),
	("registry", "0107_saved_topology_state"),
	("registry", "0108_agent_resource_kind_state"),
	("registry", "0109_preinstalled_integrations"),
	("registry", "0110_web_request_descriptor"),
	("registry", "0111_document_descriptors"),
	("registry", "0112_builtin_skill_removals"),
	("registry", "0113_task_plan_tools"),
	("registry", "0114_external_agent_kind"),
	("registry", "0115_external_agent_kind_state"),
	("registry", "0116_team_stop_tool"),
];

/// Exclude the content-store cutover to seed legacy data for its migration test.
const CONTENT_STORE_CUTOVER_MIGRATIONS: &[(&str, &str)] = &[
	("execution", "0113_content_object_references"),
	("execution", "0114_content_object_state"),
	("execution", "0115_blob_reservations"),
	("execution", "0116_blob_reservations_state"),
	("execution", "0117_blob_receipt_references"),
	("execution", "0118_blob_uploads"),
	("execution", "0119_egress_request_times"),
	("execution", "0120_event_waits"),
	("execution", "0121_invocation_refused"),
	("execution", "0122_invocation_refused_state"),
	("execution", "0123_remove_compaction_decision_storage"),
	("execution", "0124_remove_compaction_decision_storage_state"),
	("execution", "0125_remove_generated_compaction"),
	("execution", "0126_remove_generated_compaction_state"),
	("execution", "0127_remove_generated_summary"),
	("execution", "0128_remove_generated_summary_state"),
	("execution", "0129_host_connection_limits"),
	("execution", "0130_scope_refusals"),
	("execution", "0131_scope_refusals_state"),
	("execution", "0132_generation_scheduled"),
	("execution", "0133_egress_run_revocations"),
	("execution", "0134_egress_run_revocations_rls"),
	("execution", "0135_agent_plugin_data"),
	("execution", "0136_agent_plugin_data_rls"),
	("execution", "0137_agent_plugin_data_state"),
	("execution", "0138_remove_legacy_egress_tokens"),
	("execution", "0139_remove_legacy_egress_tokens_state"),
	("execution", "0140_live_preview_unconfirmed"),
	("execution", "0141_remove_research"),
	("execution", "0142_remove_research_state"),
	("execution", "0143_subnode_caps_removed"),
	("execution", "0144_subnode_caps_removed_state"),
	("execution", "0145_stints"),
	("execution", "0146_stints_row_level_security"),
	("execution", "0147_unscheduled_generations"),
	("workspaces", "0049_threads"),
	("workspaces", "0050_threads_state"),
	("workspaces", "0060_duty_template"),
	("workspaces", "0061_duty_template_check"),
	("workspaces", "0062_task_duty_script"),
	("workspaces", "0063_duty_deliveries"),
	("workspaces", "0064_duty_deliveries_row_level_security"),
	("workspaces", "0065_duty_pending_events"),
	("workspaces", "0066_deleted_duty_flow_ancestry"),
	("workspaces", "0067_task_duty_start"),
	("workspaces", "0068_task_models"),
	("workspaces", "0071_node_scratch_spaces"),
	("workspaces", "0072_default_scratch_index"),
	("workspaces", "0073_thread_scratch_wipes"),
	("workspaces", "0074_conducted_threads"),
	("workspaces", "0075_thread_card_number_index"),
	("workspaces", "0076_thread_topology"),
	("workspaces", "0077_nested_threads"),
	("workspaces", "0078_saved_topology"),
	("workspaces", "0079_duty_topology"),
	("workspaces", "0080_duty_team_choice"),
	("workspaces", "0081_node_handoffs"),
	("workspaces", "0082_nested_threads_state"),
	("workspaces", "0083_thread_root_failed_at"),
	("workspaces", "0084_duty_scratch_space"),
	("workspaces", "0085_conducted_task_plan"),
	("workspaces", "0086_duty_plan_waits"),
	("workspaces", "0087_task_plan_revisions"),
	("workspaces", "0088_node_handoff_cards"),
	("workspaces", "0089_task_plan_node_stops"),
	("workspaces", "0090_nested_task_plan_threads"),
	("workspaces", "0091_thread_queue_limits"),
	("workspaces", "0092_thread_queue_limits_row_level_security"),
	("workspaces", "0093_duty_scratch_space_halt"),
	("workspaces", "0094_task_work_queue_item"),
	("workspaces", "0095_drop_unreadable_topologies"),
	("workspaces", "0096_external_agent_findings_requirements"),
	("workspaces", "0097_playbooks"),
	("workspaces", "0098_duty_playbook_halt"),
	("workspaces", "0136_webhook_secret_version"),
	("workspaces", "0137_merge_webhook_secrets_and_findings"),
	("workspaces", "0138_webhook_secret_deletions"),
	("workspaces", "0139_durable_event_intake"),
	("workspaces", "0140_durable_event_intake_checks"),
	("workspaces", "0141_tenant_references"),
	("workspaces", "0074_task_outcome"),
	("workspaces", "0075_model_relations"),
	("workspaces", "0076_task_directive_requirements"),
	("workspaces", "0142_merge_topology_and_model_relations"),
	(
		"workspaces",
		"0143_merge_topology_and_task_directive_requirements",
	),
	("workspaces", "0144_thread_card_relation"),
	("workspaces", "0145_drop_task_plan_node_stops"),
	("workspaces", "0146_scratch_space_heartbeats"),
	("workspaces", "0147_collections"),
	("workspaces", "0148_collections_row_level_security"),
	("workspaces", "0149_collections_state"),
	("workspaces", "0150_app_aidash_data"),
	("workspaces", "0151_app_aidash_data_row_level_security"),
	("workspaces", "0152_app_aidash_data_state"),
	("workspaces", "0153_merge_heartbeats_and_app_data"),
	("workspaces", "0154_task_abandoned_by_run"),
	("workspaces", "0155_deliverable_lineage_taint"),
	("workspaces", "0156_queue_limit_tombstones"),
	("workspaces", "0157_task_updated_at"),
	("execution", "0148_threads"),
	("execution", "0149_threads_state"),
	("execution", "0150_task_executions"),
	("execution", "0151_task_executions_state"),
	("execution", "0152_stint_leases"),
	("execution", "0153_area_queue_sleep"),
	("execution", "0154_worker_stints"),
	("execution", "0155_model_calls"),
	("execution", "0156_model_call_state"),
	("execution", "0157_stdio_session_recheck"),
	("execution", "0160_stdio_session_model_state"),
	("execution", "0161_generation_subnode_cleanup"),
	("execution", "0162_scope_host_debits"),
	("execution", "0163_scope_host_debit_state"),
	("execution", "0164_model_call_recovery"),
	("execution", "0165_background_time_limit"),
	("execution", "0166_scope_connection_debits"),
	("execution", "0167_activation_stream_position"),
	("execution", "0168_activation_stream_model_state"),
	("execution", "0169_auxiliary_dispatch_deployment"),
	("execution", "0170_setting_requests"),
	("execution", "0171_setting_requests_state"),
	("execution", "0172_artifact_file_retention"),
	("execution", "0185_handover_previews"),
	("execution", "0186_handover_previews_state"),
	("execution", "0187_plugin_data_file_count"),
	("execution", "0197_unorder_runs"),
	("execution", "0198_unordered_run_bindings"),
	("execution", "0199_unpin_live_previews"),
	("execution", "0200_detach_run_area_bindings"),
	("execution", "0201_retire_area_holds"),
	("execution", "0202_tus_uploads"),
	("execution", "0203_tus_upload_model_state"),
	("execution", "0204_drive_copy_contract"),
	("execution", "0205_capacity_limits"),
	("execution", "0206_capacity_limits_state"),
	("execution", "0207_dependency_outages"),
	("execution", "0208_dependency_outages_state"),
	("execution", "0220_drive_read_dependencies"),
	("execution", "0221_drive_read_dependencies_state"),
	("execution", "0225_task_execution_pods"),
	("execution", "0226_task_execution_pod_state"),
	("execution", "0235_task_layer_fold"),
	("execution", "0236_task_layer_fold_state"),
	("execution", "0237_completion_fold_leftovers"),
	("execution", "0238_completion_fold_leftovers_state"),
	("execution", "0209_reopen_judge"),
	("execution", "0210_conducted_members"),
	("execution", "0211_question_recipient"),
	("execution", "0212_conducted_members_state"),
	("execution", "0213_addressed_question_run_scope"),
	("execution", "0239_merge_topology_and_task_layers"),
	("execution", "0239_completion_attachment_limits"),
	("execution", "0240_generation_actual_usage"),
	("execution", "0241_generation_actual_usage_state"),
	("execution", "0242_external_agent_history"),
	("execution", "0243_external_agent_history_state"),
	("execution", "0244_external_agent_sign_in"),
	("execution", "0245_external_agent_sign_in_state"),
	("execution", "0246_model_relations"),
	("execution", "0246_merge_topology_and_actual_usage"),
	("execution", "0247_task_layer_sources"),
	("execution", "0248_task_layer_release"),
	("execution", "0249_task_capacity_waits"),
	("execution", "0250_invocation_unrecorded"),
	("execution", "0251_invocation_unrecorded_state"),
	("execution", "0252_task_layer_unsaved"),
	("execution", "0253_inference_attempt_throttle"),
	("execution", "0254_task_pod_reservation"),
	("execution", "0255_task_capacity_wait_kind"),
	("execution", "0256_subnode_journal"),
	("execution", "0274_execution_cell_keys"),
	("execution", "0275_merge_subnode_journal_and_cells"),
	("execution", "0284_workload_egress_credentials"),
	("execution", "0285_gateway_row_locks"),
	("execution", "0286_merge_collaboration_execution_heads"),
	("execution", "0287_subnode_journal_index_state"),
	("execution", "0288_subnode_journal_primary_key_state"),
	("execution", "0289_journal_and_egress_constraint_state"),
	("execution", "0290_remote_preview_read_locks"),
	("execution", "0291_journal_tenant_roots"),
	("execution", "0292_egress_service_version"),
	("execution", "0293_egress_attachment_deadline"),
	("execution", "0294_task_layer_captures"),
	("execution", "0295_task_layer_captures_state"),
	("execution", "0296_tenant_references"),
	("execution", "0297_task_layer_storage"),
	("execution", "0298_merge_topology_and_model_relations"),
	("execution", "0299_task_layer_preservation_blocked"),
	("execution", "0247_external_agent_exchange_tenant"),
	("execution", "0300_merge_topology_and_external_agent_tenant"),
	("execution", "0301_layer_capture_relation"),
	("execution", "0302_egress_credential_relations"),
	("execution", "0303_provider_usage"),
	("execution", "0304_provider_usage_state"),
	("execution", "0303_context_journals"),
	("execution", "0303_task_pod_base_update"),
	("execution", "0304_context_journals_state"),
	("execution", "0301_task_layer_state_machines"),
	("execution", "0302_task_layer_state_machines_state"),
	("execution", "0303_task_layer_copy_and_fold"),
	("execution", "0304_task_layer_copy_and_fold_state"),
	("execution", "0305_event_publication"),
	("execution", "0306_upload_transfer_leases"),
	("execution", "0307_placement_wait_indexes"),
	("execution", "0308_placement_wait_fence"),
	("execution", "0303_cache_diagnostics"),
	("execution", "0304_cache_retention"),
	("execution", "0309_merge_placement_and_cache"),
	("execution", "0310_ask_delivery"),
	("execution", "0310_merge_placement_and_journals"),
	("execution", "0310_merge_task_pod_base_update"),
	("execution", "0310_run_causes"),
	("execution", "0311_run_leases"),
	("execution", "0312_run_inbox_heads"),
	("execution", "0313_card_heads"),
	("execution", "0314_settle_requests"),
	("execution", "0315_trigger_locks"),
	("execution", "0316_card_effects"),
	("execution", "0317_run_interventions"),
	("execution", "0318_merge_runner_and_card_writer"),
	("execution", "0319_merge_interventions_and_runner"),
	("execution", "0320_merge_ask_delivery"),
	("execution", "0321_merge_context_journals"),
	("execution", "0322_merge_provider_usage"),
	("execution", "0323_task_settlements"),
	("execution", "0324_external_agent_profile_holds"),
	("execution", "0325_external_agent_profile_holds_state"),
	("execution", "0326_settle_wait_state"),
	("execution", "0327_conductor_request_ledgers"),
	("execution", "0328_blob_deletion_fencing"),
	("execution", "0329_checkpoint_trees"),
	("execution", "0330_checkpoint_trees_state"),
	("execution", "0331_activation_wake_schedule"),
	("execution", "0332_card_judge_requests"),
	("execution", "0333_drive_job_staging"),
	("execution", "0334_drive_job_staging_state"),
	("execution", "0335_journal_maintenance"),
	("execution", "0336_cancelled_failure_delivery_backoff"),
	("execution", "0337_pod_heartbeats"),
	("execution", "0338_staging_claims"),
	("execution", "0339_pinned_definition_locks"),
	("identity", "0110_threads"),
	("identity", "0111_thread_member_policy"),
	("identity", "0112_budget_lineage"),
	("identity", "0113_budget_notice_delivery"),
	("identity", "0114_policy_revision_backfill"),
	("identity", "0115_suspension_resume_refusal"),
	("identity", "0118_mcp_client_sign_in"),
	("identity", "0119_model_approval_scope"),
	("identity", "0120_oauth_client_provider"),
	("identity", "0124_site_signins"),
	("identity", "0125_site_signins_rls"),
	("identity", "0126_site_signins_state"),
	("identity", "0127_tenant_embedding_settings"),
	("identity", "0128_tenant_embedding_settings_rls"),
	("identity", "0129_tenant_embedding_settings_guard"),
	("knowledge", "0058_threads"),
	("knowledge", "0059_threads_state"),
	("knowledge", "0060_engine_job_error_detail"),
	("knowledge", "0061_keyless_openai_compatible"),
	("knowledge", "0062_thread_index_fallback"),
	("knowledge", "0063_deletion_marks"),
	("knowledge", "0064_memory_read_source_lifetime"),
	("federation", "0030_threads"),
	("federation", "0031_transaction_parts"),
	("federation", "0032_transaction_parts_state"),
	("registry", "0098_prune_definition_fields"),
	("registry", "0099_thread_target_kinds"),
	("registry", "0100_registry_kind_check"),
	("registry", "0101_registry_kind_state"),
	("registry", "0102_thread_target_kind_state"),
	("registry", "0103_reference_document_texts"),
	("registry", "0104_reference_document_text_state"),
	("registry", "0105_task_outcome_tool"),
	("registry", "0106_reply_room"),
	("registry", "0107_reply_room_state"),
	("registry", "0105_conductor_tools"),
	("registry", "0106_saved_topologies"),
	("registry", "0107_saved_topology_state"),
	("registry", "0108_agent_resource_kind_state"),
	("registry", "0109_preinstalled_integrations"),
	("registry", "0110_web_request_descriptor"),
	("registry", "0111_document_descriptors"),
	("registry", "0112_builtin_skill_removals"),
	("registry", "0113_task_plan_tools"),
	("registry", "0114_external_agent_kind"),
	("registry", "0115_external_agent_kind_state"),
	("registry", "0116_team_stop_tool"),
];

/// Goal and Completion Message migrations depend on the Thread and Model Call
/// tables and replace the Completion Gate's Registry contract.
const GOAL_MIGRATIONS: &[(&str, &str)] = &[
	("execution", "0188_goal_judge_calls"),
	("execution", "0189_outside_versions"),
	("execution", "0190_retire_completion_gate"),
	("execution", "0191_authorization_read_model_state"),
	("federation", "0033_retire_artifact_reads"),
	("federation", "0034_completion_settlement_v2"),
	("identity", "0130_goal_judge_model"),
	("identity", "0131_model_relations"),
	("identity", "0131_thread_card_defaults"),
	("identity", "0132_conductor_model"),
	("identity", "0133_disabled_preinstalled_tools"),
	("identity", "0134_task_pod_capacity"),
	("identity", "0135_topology_max_rounds"),
	("identity", "0156_cell_directory"),
	("identity", "0157_cell_names"),
	("identity", "0176_deployment_administrator_tokens"),
	("identity", "0177_merge_cells_and_administrator_tokens"),
	("identity", "0146_run_only_discovery_reads"),
	("identity", "0178_merge_discovery_reads"),
	("identity", "0179_cell_node_copies"),
	("identity", "0180_cell_generation"),
	("identity", "0181_merge_topology_and_model_relations"),
	("identity", "0182_decision_counts"),
	("identity", "0183_decision_count_guards"),
	("identity", "0182_run_inputs"),
	("identity", "0183_run_inputs_keys"),
	("identity", "0184_merge_decisions_and_inputs"),
	("identity", "0185_cache_placement"),
	("identity", "0186_remote_execution_resume"),
	("identity", "0187_plan_refresh_claims"),
	("identity", "0188_plan_refresh_claims_state"),
	("identity", "0189_oauth_client_changes"),
	("identity", "0190_retired_secret_resources"),
	("identity", "0191_identity_restorations"),
	("identity", "0200_time_zones"),
	("identity", "0192_site_signin_claims"),
	("identity", "0193_site_signin_claims_state"),
	("identity", "0194_oauth_refresh_claims"),
	("identity", "0195_oauth_refresh_claims_state"),
	("identity", "0196_tenant_secret_claims"),
	("identity", "0197_tenant_secret_claims_state"),
	("identity", "0198_provider_credential_claims"),
	("identity", "0199_provider_credential_claims_state"),
	("identity", "0201_journal_retention"),
	("identity", "0202_tenant_home_local"),
	("identity", "0203_decision_counts_state"),
	("identity", "0204_relay_runs"),
	("workspaces", "0074_conducted_threads"),
	("workspaces", "0075_thread_card_number_index"),
	("workspaces", "0076_thread_topology"),
	("workspaces", "0077_nested_threads"),
	("workspaces", "0078_saved_topology"),
	("workspaces", "0079_duty_topology"),
	("workspaces", "0080_duty_team_choice"),
	("workspaces", "0081_node_handoffs"),
	("workspaces", "0082_nested_threads_state"),
	("workspaces", "0083_thread_root_failed_at"),
	("workspaces", "0084_duty_scratch_space"),
	("workspaces", "0085_conducted_task_plan"),
	("workspaces", "0086_duty_plan_waits"),
	("workspaces", "0087_task_plan_revisions"),
	("workspaces", "0088_node_handoff_cards"),
	("workspaces", "0089_task_plan_node_stops"),
	("workspaces", "0090_nested_task_plan_threads"),
	("workspaces", "0091_thread_queue_limits"),
	("workspaces", "0092_thread_queue_limits_row_level_security"),
	("workspaces", "0093_duty_scratch_space_halt"),
	("workspaces", "0094_task_work_queue_item"),
	("workspaces", "0095_drop_unreadable_topologies"),
	("workspaces", "0096_external_agent_findings_requirements"),
	("workspaces", "0097_playbooks"),
	("workspaces", "0098_duty_playbook_halt"),
	("workspaces", "0136_webhook_secret_version"),
	("workspaces", "0137_merge_webhook_secrets_and_findings"),
	("workspaces", "0138_webhook_secret_deletions"),
	("workspaces", "0139_durable_event_intake"),
	("workspaces", "0140_durable_event_intake_checks"),
	("workspaces", "0141_tenant_references"),
	("workspaces", "0074_task_outcome"),
	("workspaces", "0075_model_relations"),
	("workspaces", "0076_task_directive_requirements"),
	("workspaces", "0142_merge_topology_and_model_relations"),
	(
		"workspaces",
		"0143_merge_topology_and_task_directive_requirements",
	),
	("workspaces", "0144_thread_card_relation"),
	("workspaces", "0145_drop_task_plan_node_stops"),
	("workspaces", "0146_scratch_space_heartbeats"),
	("workspaces", "0147_collections"),
	("workspaces", "0148_collections_row_level_security"),
	("workspaces", "0149_collections_state"),
	("workspaces", "0150_app_aidash_data"),
	("workspaces", "0151_app_aidash_data_row_level_security"),
	("workspaces", "0152_app_aidash_data_state"),
	("workspaces", "0153_merge_heartbeats_and_app_data"),
	("workspaces", "0154_task_abandoned_by_run"),
	("workspaces", "0155_deliverable_lineage_taint"),
	("workspaces", "0156_queue_limit_tombstones"),
	("workspaces", "0157_task_updated_at"),
	("workspaces", "0069_task_goals"),
	("workspaces", "0070_completion_messages"),
];

const REGISTRY_PRUNING_MIGRATIONS: &[(&str, &str)] = &[
	("registry", "0098_prune_definition_fields"),
	("registry", "0099_thread_target_kinds"),
	("registry", "0100_registry_kind_check"),
	("registry", "0101_registry_kind_state"),
	("registry", "0102_thread_target_kind_state"),
	("registry", "0103_reference_document_texts"),
	("registry", "0104_reference_document_text_state"),
	("registry", "0105_task_outcome_tool"),
	("registry", "0106_reply_room"),
	("registry", "0107_reply_room_state"),
	("registry", "0105_conductor_tools"),
	("registry", "0106_saved_topologies"),
	("registry", "0107_saved_topology_state"),
	("registry", "0108_agent_resource_kind_state"),
	("registry", "0109_preinstalled_integrations"),
	("registry", "0110_web_request_descriptor"),
	("registry", "0111_document_descriptors"),
	("registry", "0112_builtin_skill_removals"),
	("registry", "0113_task_plan_tools"),
	("registry", "0114_external_agent_kind"),
	("registry", "0115_external_agent_kind_state"),
	("registry", "0116_team_stop_tool"),
];

const SCRATCH_MIGRATIONS: &[(&str, &str)] = &[
	("execution", "0197_unorder_runs"),
	("execution", "0198_unordered_run_bindings"),
	("execution", "0199_unpin_live_previews"),
	("execution", "0200_detach_run_area_bindings"),
	("execution", "0201_retire_area_holds"),
	("workspaces", "0071_node_scratch_spaces"),
	("workspaces", "0072_default_scratch_index"),
	("workspaces", "0073_thread_scratch_wipes"),
	("workspaces", "0074_conducted_threads"),
	("workspaces", "0075_thread_card_number_index"),
	("workspaces", "0076_thread_topology"),
	("workspaces", "0077_nested_threads"),
	("workspaces", "0078_saved_topology"),
	("workspaces", "0079_duty_topology"),
	("workspaces", "0080_duty_team_choice"),
	("workspaces", "0081_node_handoffs"),
	("workspaces", "0082_nested_threads_state"),
	("workspaces", "0083_thread_root_failed_at"),
	("workspaces", "0084_duty_scratch_space"),
	("workspaces", "0085_conducted_task_plan"),
	("workspaces", "0086_duty_plan_waits"),
	("workspaces", "0087_task_plan_revisions"),
	("workspaces", "0088_node_handoff_cards"),
	("workspaces", "0089_task_plan_node_stops"),
	("workspaces", "0090_nested_task_plan_threads"),
	("workspaces", "0091_thread_queue_limits"),
	("workspaces", "0092_thread_queue_limits_row_level_security"),
	("workspaces", "0093_duty_scratch_space_halt"),
	("workspaces", "0094_task_work_queue_item"),
	("workspaces", "0095_drop_unreadable_topologies"),
	("workspaces", "0096_external_agent_findings_requirements"),
	("workspaces", "0097_playbooks"),
	("workspaces", "0098_duty_playbook_halt"),
	("workspaces", "0136_webhook_secret_version"),
	("workspaces", "0137_merge_webhook_secrets_and_findings"),
	("workspaces", "0138_webhook_secret_deletions"),
	("workspaces", "0139_durable_event_intake"),
	("workspaces", "0140_durable_event_intake_checks"),
	("workspaces", "0141_tenant_references"),
	("workspaces", "0074_task_outcome"),
	("workspaces", "0075_model_relations"),
	("workspaces", "0076_task_directive_requirements"),
	("workspaces", "0142_merge_topology_and_model_relations"),
	(
		"workspaces",
		"0143_merge_topology_and_task_directive_requirements",
	),
	("workspaces", "0144_thread_card_relation"),
	("workspaces", "0145_drop_task_plan_node_stops"),
	("workspaces", "0146_scratch_space_heartbeats"),
	("workspaces", "0147_collections"),
	("workspaces", "0148_collections_row_level_security"),
	("workspaces", "0149_collections_state"),
	("workspaces", "0150_app_aidash_data"),
	("workspaces", "0151_app_aidash_data_row_level_security"),
	("workspaces", "0152_app_aidash_data_state"),
	("workspaces", "0153_merge_heartbeats_and_app_data"),
	("workspaces", "0154_task_abandoned_by_run"),
	("workspaces", "0155_deliverable_lineage_taint"),
	("workspaces", "0156_queue_limit_tombstones"),
	("workspaces", "0157_task_updated_at"),
	("execution", "0202_tus_uploads"),
	("execution", "0203_tus_upload_model_state"),
	("execution", "0204_drive_copy_contract"),
	("execution", "0205_capacity_limits"),
	("execution", "0206_capacity_limits_state"),
	("execution", "0207_dependency_outages"),
	("execution", "0208_dependency_outages_state"),
	("execution", "0220_drive_read_dependencies"),
	("execution", "0221_drive_read_dependencies_state"),
	("execution", "0225_task_execution_pods"),
	("execution", "0226_task_execution_pod_state"),
	("execution", "0235_task_layer_fold"),
	("execution", "0236_task_layer_fold_state"),
	("execution", "0237_completion_fold_leftovers"),
	("execution", "0238_completion_fold_leftovers_state"),
	("execution", "0209_reopen_judge"),
	("execution", "0210_conducted_members"),
	("execution", "0211_question_recipient"),
	("execution", "0212_conducted_members_state"),
	("execution", "0213_addressed_question_run_scope"),
	("execution", "0239_merge_topology_and_task_layers"),
	("execution", "0239_completion_attachment_limits"),
	("execution", "0240_generation_actual_usage"),
	("execution", "0241_generation_actual_usage_state"),
	("execution", "0242_external_agent_history"),
	("execution", "0243_external_agent_history_state"),
	("execution", "0244_external_agent_sign_in"),
	("execution", "0245_external_agent_sign_in_state"),
	("execution", "0246_merge_topology_and_actual_usage"),
	("execution", "0247_task_layer_sources"),
	("execution", "0248_task_layer_release"),
	("execution", "0249_task_capacity_waits"),
	("execution", "0250_invocation_unrecorded"),
	("execution", "0251_invocation_unrecorded_state"),
	("execution", "0252_task_layer_unsaved"),
	("execution", "0253_inference_attempt_throttle"),
	("execution", "0254_task_pod_reservation"),
	("execution", "0255_task_capacity_wait_kind"),
	("execution", "0256_subnode_journal"),
	("execution", "0274_execution_cell_keys"),
	("execution", "0275_merge_subnode_journal_and_cells"),
	("execution", "0284_workload_egress_credentials"),
	("execution", "0285_gateway_row_locks"),
	("execution", "0286_merge_collaboration_execution_heads"),
	("execution", "0287_subnode_journal_index_state"),
	("execution", "0288_subnode_journal_primary_key_state"),
	("execution", "0289_journal_and_egress_constraint_state"),
	("execution", "0290_remote_preview_read_locks"),
	("execution", "0291_journal_tenant_roots"),
	("execution", "0292_egress_service_version"),
	("execution", "0293_egress_attachment_deadline"),
	("execution", "0294_task_layer_captures"),
	("execution", "0295_task_layer_captures_state"),
	("execution", "0296_tenant_references"),
	("execution", "0297_task_layer_storage"),
	("execution", "0246_model_relations"),
	("execution", "0298_merge_topology_and_model_relations"),
	("execution", "0299_task_layer_preservation_blocked"),
	("execution", "0247_external_agent_exchange_tenant"),
	("execution", "0300_merge_topology_and_external_agent_tenant"),
	("execution", "0301_layer_capture_relation"),
	("execution", "0302_egress_credential_relations"),
	("execution", "0303_provider_usage"),
	("execution", "0304_provider_usage_state"),
	("execution", "0303_context_journals"),
	("execution", "0303_task_pod_base_update"),
	("execution", "0304_context_journals_state"),
	("execution", "0301_task_layer_state_machines"),
	("execution", "0302_task_layer_state_machines_state"),
	("execution", "0303_task_layer_copy_and_fold"),
	("execution", "0304_task_layer_copy_and_fold_state"),
	("execution", "0305_event_publication"),
	("execution", "0306_upload_transfer_leases"),
	("execution", "0307_placement_wait_indexes"),
	("execution", "0308_placement_wait_fence"),
	("execution", "0303_cache_diagnostics"),
	("execution", "0304_cache_retention"),
	("execution", "0309_merge_placement_and_cache"),
	("execution", "0310_ask_delivery"),
	("execution", "0310_merge_placement_and_journals"),
	("execution", "0310_merge_task_pod_base_update"),
	("execution", "0310_run_causes"),
	("execution", "0311_run_leases"),
	("execution", "0312_run_inbox_heads"),
	("execution", "0313_card_heads"),
	("execution", "0314_settle_requests"),
	("execution", "0315_trigger_locks"),
	("execution", "0316_card_effects"),
	("execution", "0317_run_interventions"),
	("execution", "0318_merge_runner_and_card_writer"),
	("execution", "0319_merge_interventions_and_runner"),
	("execution", "0320_merge_ask_delivery"),
	("execution", "0321_merge_context_journals"),
	("execution", "0322_merge_provider_usage"),
	("execution", "0323_task_settlements"),
	("execution", "0324_external_agent_profile_holds"),
	("execution", "0325_external_agent_profile_holds_state"),
	("execution", "0326_settle_wait_state"),
	("execution", "0327_conductor_request_ledgers"),
	("execution", "0328_blob_deletion_fencing"),
	("execution", "0329_checkpoint_trees"),
	("execution", "0330_checkpoint_trees_state"),
	("execution", "0331_activation_wake_schedule"),
	("execution", "0332_card_judge_requests"),
	("execution", "0333_drive_job_staging"),
	("execution", "0334_drive_job_staging_state"),
	("execution", "0335_journal_maintenance"),
	("execution", "0336_cancelled_failure_delivery_backoff"),
	("execution", "0337_pod_heartbeats"),
	("execution", "0338_staging_claims"),
	("execution", "0339_pinned_definition_locks"),
];

/// Guard against a hung reversal (#1016). Reinhardt rebuilds state for each
/// physical rollback. Reversing 740 migrations took 321 seconds on a loaded
/// host at background priority when reproducing CI run 49766924884.
const REVERSE_TO_ZERO: Duration = Duration::from_secs(600);

// Read one snapshot per rollback. FilesystemSource::get_migration parses
// every file on each call, including for a lookup by name.
fn migration_in(history: &[Migration], app: &str, name: &str) -> Migration {
	history
		.iter()
		.find(|m| m.app_label == app && m.name == name)
		.unwrap_or_else(|| panic!("missing migration {app}.{name}"))
		.clone()
}

/// Reverses the rename of `runs` (#1009), and the Stint trigger that names the
/// renamed table, as a dependency-ordered rollback would, so an earlier
/// migration that names the table can be rolled back alone on a full history.
async fn reverse_task_executions(
	fixture: &MigrationFixture,
	history: Vec<Migration>,
) -> DatabaseMigrationExecutor {
	let mut renamed = Vec::new();
	for name in [
		"0150_task_executions",
		"0151_task_executions_state",
		"0152_stint_leases",
		"0153_area_queue_sleep",
		"0154_worker_stints",
		"0155_model_calls",
		"0156_model_call_state",
		"0157_stdio_session_recheck",
		"0160_stdio_session_model_state",
		"0161_generation_subnode_cleanup",
		"0162_scope_host_debits",
		"0163_scope_host_debit_state",
		"0164_model_call_recovery",
		"0165_background_time_limit",
		"0166_scope_connection_debits",
		"0167_activation_stream_position",
		"0168_activation_stream_model_state",
		"0169_auxiliary_dispatch_deployment",
		"0170_setting_requests",
		"0171_setting_requests_state",
		// 0172's artifacts trigger and function left with the table in
		// workspaces/0070, which stays applied here, so 0172 is not reversed.
		"0185_handover_previews",
		"0186_handover_previews_state",
		"0187_plugin_data_file_count",
	] {
		renamed.push(migration_in(&history, "execution", name));
	}
	for &(app, name) in GOAL_MIGRATIONS
		.iter()
		.filter(|(app, name)| *app == "execution" || *name == "0034_completion_settlement_v2")
		.chain(DRIVE_MIGRATIONS)
	{
		renamed.push(migration_in(&history, app, name));
	}
	for &(app, name) in SCRATCH_MIGRATIONS
		.iter()
		.filter(|(app, _)| *app == "execution")
	{
		renamed.push(migration_in(&history, app, name));
	}
	// Reverse the replacement before dropping execution's original lock function.
	renamed.push(migration_in(
		&history,
		"registry",
		"0125_playbook_definition_lock",
	));
	renamed.push(migration_in(&history, "identity", "0182_run_inputs"));
	renamed.push(migration_in(&history, "identity", "0183_run_inputs_keys"));
	// The rollback runs from the end of this list. The retirement of the legacy
	// memory engine follows the whole execution chain and dropped row lock
	// functions that execution/0285 drops again, so it reverses first.
	for name in [
		"0088_retire_legacy_hindsight",
		"0089_retire_legacy_hindsight_state",
		"0090_repair_retired_memory_provenance",
		"0091_drive_index_relations",
	] {
		renamed.push(migration_in(&history, "knowledge", name));
	}
	let mut executor =
		DatabaseMigrationExecutor::new(fixture.connection.clone()).with_migration_history(history);
	executor.rollback_migrations(&renamed).await.unwrap();
	executor
}

const DRIVE_MIGRATIONS: &[(&str, &str)] = &[
	("execution", "0192_node_drives"),
	("execution", "0193_drive_reads"),
	("execution", "0194_drive_model_state"),
	("execution", "0195_drive_departed_folders"),
	("execution", "0196_drive_tool_contract"),
	("knowledge", "0065_drive_index"),
	("knowledge", "0066_drive_index_state"),
	("knowledge", "0067_drive_index_files"),
	("knowledge", "0068_drive_index_files_state"),
	// Its descendant also reverses before the Drive chain.
	("knowledge", "0069_memory_request_scope"),
	("knowledge", "0069_actual_model_usage"),
	("knowledge", "0070_memory_learning_enrollments"),
	("knowledge", "0071_closing_inference_prefixes"),
	("knowledge", "0072_memory_deletion_replay_fences"),
	("knowledge", "0073_merge_topology_and_memory_learning"),
	("knowledge", "0073_model_relations"),
	("knowledge", "0074_merge_topology_and_model_relations"),
	("knowledge", "0075_memory_documents"),
	("knowledge", "0076_memory_documents_state"),
	("knowledge", "0077_memory_lookup"),
	("knowledge", "0077_dreaming"),
	("knowledge", "0078_dreaming_state"),
	("knowledge", "0079_merge_memory_lookup_and_dreaming"),
	("knowledge", "0080_tenant_dreaming_candidates"),
	("knowledge", "0081_tenant_dreaming_candidates_state"),
	("knowledge", "0075_embedding_attempts"),
	("knowledge", "0076_embedding_attempts_state"),
	("knowledge", "0077_drive_index_staging"),
	("knowledge", "0078_drive_index_staging_state"),
	("knowledge", "0082_merge_drive_and_tenant_dreaming"),
	("knowledge", "0083_memory_verification"),
	("knowledge", "0084_memory_start_deliveries"),
	("knowledge", "0085_memory_hint_sources"),
	("knowledge", "0086_memory_reconciliation"),
	("knowledge", "0087_memory_reconciliation_state"),
	// Later retirement steps are appended after the execution chain in rollback order.
];

async fn history_size() -> usize {
	FilesystemSource::new(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"))
		.all_migrations()
		.await
		.unwrap()
		.len()
}

async fn purge_fixture_node(pool: &PgPool, tenant: &str, node: &str) {
	let mut tx = pool.begin().await.unwrap();
	// Production purges Drive contents and their parent before the Node.
	// These schema fixtures only have the empty Drive created with the Node.
	let drive = sqlx::query("DELETE FROM drives WHERE tenant = $1 AND node = $2 AND head = 0")
		.bind(tenant)
		.bind(node)
		.execute(&mut *tx)
		.await
		.unwrap();
	assert_eq!(drive.rows_affected(), 1);
	sqlx::query("DELETE FROM nodes WHERE tenant = $1 AND name = $2")
		.bind(tenant)
		.bind(node)
		.execute(&mut *tx)
		.await
		.unwrap();
	tx.commit().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn native_history_uses_typed_schema_operations_and_lf_sql_assets() {
	// Arrange: the native history is the only schema identity source.
	let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations");
	// Act: load every external SQL asset through the native filesystem source.
	let migrations = FilesystemSource::new(&root).all_migrations().await.unwrap();
	// A new migration must extend its app's single head, including state-only
	// checkpoints; migrate alone can otherwise accept a forked graph.
	let mut graph = reinhardt::db::migrations::MigrationGraph::new();
	for migration in &migrations {
		graph.add_migration(
			reinhardt::db::migrations::MigrationKey::new(&migration.app_label, &migration.name),
			migration
				.dependencies
				.iter()
				.map(|(app, name)| reinhardt::db::migrations::MigrationKey::new(app, name))
				.collect(),
		);
	}
	// Cross-app dependencies consume federation/0007_model_state globally.
	// The Node chain also extends 0013, so the global graph has one federation leaf.
	let conflicts = graph.detect_conflicts();
	assert!(
		conflicts.is_empty(),
		"unexpected migration leaves: {conflicts:?}"
	);
	// Each app's own head: the migration of the app that every other one of
	// its migrations precedes, through any app. Execution 0150 follows the
	// heads of the apps whose histories name `runs`, so global leaves would
	// hide those heads, and some apps continue through another app's chain.
	let mut ancestors: BTreeMap<(String, String), BTreeSet<(String, String)>> = Default::default();
	let key = |m: &reinhardt::db::migrations::Migration| (m.app_label.clone(), m.name.clone());
	let by_key = migrations
		.iter()
		.map(|m| (key(m), m))
		.collect::<BTreeMap<_, _>>();
	for migration in &migrations {
		let mut seen = BTreeSet::new();
		let mut stack = migration.dependencies.clone();
		while let Some(dependency) = stack.pop() {
			if seen.insert(dependency.clone())
				&& let Some(parent) = by_key.get(&dependency)
			{
				stack.extend(parent.dependencies.iter().cloned());
			}
		}
		ancestors.insert(key(migration), seen);
	}
	let app_heads = |app: &str| {
		migrations
			.iter()
			.filter(|m| m.app_label == app)
			.filter(|m| {
				!migrations
					.iter()
					.any(|later| later.app_label == app && ancestors[&key(later)].contains(&key(m)))
			})
			.map(|m| m.name.clone())
			.collect::<Vec<_>>()
	};
	let apps = migrations
		.iter()
		.map(|m| m.app_label.as_str())
		.collect::<BTreeSet<_>>();
	assert_eq!(
		apps,
		BTreeSet::from([
			"execution",
			"federation",
			"identity",
			"knowledge",
			"marketplace",
			"operations",
			"registry",
			"workspaces",
		])
	);
	for app in &apps {
		let heads = app_heads(app);
		assert_eq!(
			heads.len(),
			1,
			"app {app} must have a single linear migration head, got {heads:?}"
		);
	}
	// Assert: retain the physical graph, model snapshots, and all supported tables.
	assert!(
		migrations
			.iter()
			.any(|m| m.name == "0022_memory_receiver_caches")
	);
	assert!(
		migrations
			.iter()
			.filter(|migration| migration.state_only)
			.count() >= 201,
		"retain baseline state-only migrations"
	);
	let tables = migrations
		.iter()
		.filter(|migration| !migration.state_only)
		.flat_map(|migration| &migration.operations)
		.filter(|operation| {
			matches!(
				operation,
				reinhardt::db::migrations::Operation::CreateTable { .. }
			)
		})
		.count();
	assert!(tables >= 117, "retain every baseline and new memory table");
	// The repository allocates each Run's progress sequence; the physical
	// column has no identity, so the logical state must not claim one.
	let progress_seq = migrations
		.iter()
		.filter(|migration| migration.state_only)
		.flat_map(|migration| &migration.operations)
		.find_map(|operation| match operation {
			reinhardt::db::migrations::Operation::CreateTable { name, columns, .. }
				if name == "inference_progress" =>
			{
				columns.iter().find(|column| column.name == "seq")
			}
			_ => None,
		})
		.unwrap();
	assert!(progress_seq.primary_key && !progress_seq.auto_increment);
	for migration in migrations
		.iter()
		.filter(|migration| migration.database_only)
	{
		for operation in &migration.operations {
			if let reinhardt::db::migrations::Operation::RunSQL { sql, reverse_sql } = operation {
				assert!(
					reverse_sql.is_some()
						|| matches!(
							(migration.app_label.as_str(), migration.name.as_str()),
							("registry", "0054_remove_agent_cluster")
								| ("registry", "0098_prune_definition_fields")
								| ("registry", "0099_thread_target_kinds")
								| ("execution", "0089_remove_agent_cluster")
								// Discarded journals cannot be restored (#1107).
								| ("federation", "0031_transaction_parts")
						),
					"{}.{}",
					migration.app_label,
					migration.name
				);
				assert!(
					!sql.starts_with("CREATE TABLE")
						&& !sql.starts_with("CREATE INDEX")
						&& !sql.starts_with("CREATE UNIQUE INDEX"),
					"{}: {sql}",
					migration.name
				);
				if sql.starts_with("ALTER TABLE")
					&& (migration.app_label.as_str(), migration.name.as_str())
						== ("identity", "0020_tenancy_schema")
				{
					// The pinned typed AlterColumn renders no NOT NULL change.
					assert_eq!(
						sql.trim(),
						"ALTER TABLE public.dashboard_administration_history ALTER COLUMN identity_id DROP NOT NULL;"
					);
				} else if sql.starts_with("ALTER TABLE")
					&& sql.contains(" ENABLE ROW LEVEL SECURITY;")
				{
					// A schema migration can carry a policy asset too. Recognize
					// its contents and require the same exact reversible template
					// as database::policy's migration scanner (#6770).
					let tables = sql
						.lines()
						.filter_map(|line| {
							line.strip_prefix("ALTER TABLE public.")?
								.strip_suffix(" ENABLE ROW LEVEL SECURITY;")
						})
						.collect::<Vec<_>>();
					assert!(!tables.is_empty(), "{}: {sql}", migration.name);
					policy_assets::assert_template(
						&format!("{}.{}", migration.app_label, migration.name),
						&tables,
						sql,
						reverse_sql.as_deref(),
					);
				} else if (migration.app_label.as_str(), migration.name.as_str())
					== ("registry", "0068_reject_new_compaction_deciders")
				{
					assert!(sql.contains("ADD CONSTRAINT registry_no_compaction_decider"));
					assert!(sql.contains("NOT VALID"));
					assert!(
						reverse_sql
							.as_deref()
							.unwrap()
							.contains("DROP CONSTRAINT registry_no_compaction_decider")
					);
				} else if (migration.app_label.as_str(), migration.name.as_str())
					== ("registry", "0100_registry_kind_check")
				{
					assert!(sql.starts_with(
						"ALTER TABLE public.registry ADD CONSTRAINT registry_active_kind"
					));
					assert!(sql.contains("NOT VALID"));
					assert_eq!(
						reverse_sql.as_deref().map(str::trim),
						Some("ALTER TABLE public.registry DROP CONSTRAINT registry_active_kind;")
					);
				} else if sql.starts_with("ALTER TABLE") {
					// These PostgreSQL JSONB CHECK replacements use reversible SQL
					// assets because the filesystem loader resolves assets in RunSQL.
					let check = match (migration.app_label.as_str(), migration.name.as_str()) {
						("knowledge", "0024_openrouter_embeddings") => {
							Some("semantic_indexes_revision")
						}
						("registry", "0014_openrouter_embeddings") => {
							Some("registry_embedding_config")
						}
						_ => None,
					};
					assert!(
						sql.contains("ADD GENERATED ALWAYS AS IDENTITY")
							|| check.is_some_and(|name| {
								sql.contains(&format!("DROP CONSTRAINT {name};"))
									&& sql.contains(&format!("ADD CONSTRAINT {name} CHECK ("))
							}),
						"{}: {sql}",
						migration.name
					);
				}
			}
		}
	}
	let mut directories = vec![root];
	while let Some(directory) = directories.pop() {
		for entry in std::fs::read_dir(directory).unwrap() {
			let path = entry.unwrap().path();
			if path.is_dir() {
				directories.push(path);
			} else {
				let content = std::fs::read_to_string(&path).unwrap();
				assert!(
					!content.chars().any(|c| matches!(
						c,
						'\r' | '\u{b}' | '\u{c}' | '\u{85}' | '\u{2028}' | '\u{2029}'
					)),
					"{}",
					path.display()
				);
			}
		}
	}
}

#[rstest]
#[case::fresh(false)]
#[case::upgrade(true)]
#[tokio::test]
async fn journal_references_both_tenant_and_thread(
	#[case] upgrade: bool,
	#[future] fresh_database: MigrationFixture,
) {
	let fixture = fresh_database.await;
	if upgrade {
		fixture
			.migrate_excluding(&[("execution", "0291_journal_tenant_roots")])
			.await;
	}
	fixture.migrate().await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	for table in [
		"subnode_journal_events",
		"subnode_journal_items",
		"subnode_journal_participants",
	] {
		let query = Query::select()
			.expr(Expr::cust("pg_get_constraintdef(oid)"))
			.from("pg_constraint")
			.and_where(Expr::col("conrelid").eq(Expr::cust("to_regclass($1)")))
			.and_where(Expr::col("contype").eq("f"))
			.and_where(Expr::col("convalidated"))
			.to_string(PostgresQueryBuilder);
		let keys: Vec<String> = sqlx::query_scalar(&query)
			.bind(table)
			.fetch_all(&pool)
			.await
			.unwrap();
		for expected in [
			"FOREIGN KEY (tenant) REFERENCES tenants(name)",
			"FOREIGN KEY (tenant, subnode) REFERENCES threads(tenant, id)",
		] {
			assert!(
				keys.iter().any(|key| key.starts_with(expected)),
				"{table} {keys:?}"
			);
		}
	}
}

struct MigrationFixture {
	connection: BackendConnection,
	url: String,
	directory: TempDir,
	_container: postgres::CertifiedPostgres,
}

#[fixture]
async fn fresh_database(
	#[future] postgres_container: postgres::PostgresInstance,
	temp_dir: TempDir,
) -> MigrationFixture {
	let (container, pool, _, url) = postgres_container.await;
	pool.close().await;
	MigrationFixture {
		connection: BackendConnection::connect_postgres_with_pool_size(&url, Some(4))
			.await
			.unwrap(),
		url,
		directory: temp_dir,
		_container: container,
	}
}

#[rstest]
#[tokio::test]
async fn cell_migrations_apply_to_both_groups_and_startup_names_the_lagging_cell(
	#[future] fresh_database: MigrationFixture,
	#[future]
	#[from(fresh_database)]
	second: MigrationFixture,
) {
	let first = fresh_database.await;
	let second = second.await;
	let directory = first.directory.path();
	let first_db =
		postgres::prepare_database(&first.url, "cell_test", postgres::PgroongaRecovery::Off).await;
	let second_db =
		postgres::prepare_database(&second.url, "cell_test", postgres::PgroongaRecovery::Off).await;
	let mut migrate = deployment_command(&first_db.owner_url, directory);
	let cell_settings = moved_channel::second_cell_settings(&second_db.owner_url);
	std::fs::write(directory.join("settings/container.toml"), cell_settings).unwrap();
	let migrated = migrate.arg("migrate").output().await.unwrap();
	assert!(
		migrated.status.success(),
		"{}",
		String::from_utf8_lossy(&migrated.stderr)
	);
	for db in [&first_db, &second_db] {
		let pool = PgPool::connect(&db.owner_url).await.unwrap();
		let count: i64 = sqlx::query_scalar("SELECT count(*) FROM information_schema.columns WHERE table_schema='public' AND table_name='node_names' AND column_name='cell'")
			.fetch_one(&pool).await.unwrap();
		assert_eq!(count, 1);
	}

	let pool = PgPool::connect(&second_db.owner_url).await.unwrap();
	let source_pool = PgPool::connect(&first_db.owner_url).await.unwrap();
	let node = aidash_domain::nodes::NodeName::derived("cell-probe").to_string();
	for db in [&pool, &source_pool] {
		let mut tx = aidash_server::database::scope::begin_fixture_deployment(db)
			.await
			.unwrap();
		sqlx::query("INSERT INTO tenants (name,label,created_at,created_by_kind) VALUES ('acme', 'Acme',now(),'deployment_administrator') ON CONFLICT DO NOTHING")
			.execute(&mut *tx).await.unwrap();
		sqlx::query("INSERT INTO node_names (name,tenant,created_at) VALUES ($1,'acme',now())")
			.bind(&node)
			.execute(&mut *tx)
			.await
			.unwrap();
		tx.commit().await.unwrap();
	}
	// Like a provisioned Tenant, the destination has an initial policy
	// before Node-owned credentials arrive. Only the home snapshot grants access.
	let mut destination = aidash_server::database::scope::begin_fixture_deployment(&pool)
		.await
		.unwrap();
	let initial = Query::insert()
		.into_table("authorization_bundles")
		.columns(["tenant", "revision", "document"])
		.values_panic([
			Expr::value("acme"),
			Expr::value(1_i64),
			Expr::value(json!({"tenant":"acme", "subjects":{}, "policies":[]})),
		])
		.to_string(PostgresQueryBuilder);
	sqlx::query(&initial)
		.execute(&mut *destination)
		.await
		.unwrap();
	destination.commit().await.unwrap();
	let mut tx = aidash_server::database::native::Pool::from(source_pool.clone())
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	aidash_server::database::native::query("INSERT INTO authorization_bundles (tenant,revision,document) VALUES ('acme',1,$1) ON CONFLICT DO NOTHING")
		.bind(json!({"tenant":"acme","subjects":{"alice":{"kind":"user"},"bob":{"kind":"user"},"local-reader":{"kind":"agent","node":node}},
            "policies":[{"id":"read-and-post","effect":"allow","subjects":{"any":true},"actions":["*"],"resources":{"kinds":["*"]}}]})).execute(&mut *tx).await.unwrap();
	// Normal Tenant policy writes record their audit revision at home.
	let record = Query::insert()
		.into_table("authorization_revisions")
		.columns(["tenant", "revision", "document", "actor"])
		.from_subquery(
			Query::select()
				.columns(["tenant", "revision", "document"])
				.expr(Expr::value("fixture"))
				.from("authorization_bundles")
				.and_where(Expr::col("tenant").eq("acme"))
				.to_owned(),
		)
		.to_string(PostgresQueryBuilder);
	tx.execute(&record, vec![]).await.unwrap();
	aidash_server::database::native::query("INSERT INTO nodes(name,tenant,label,is_default,created_at,created_by_kind) VALUES ($1,'acme','Source',false,now(),'deployment_administrator')")
		.bind(&node).execute(&mut *tx).await.unwrap();
	let register = Query::insert()
		.into_table(Alias::new("cell_directory_cells"))
		.columns([Alias::new("name")])
		.values_panic(["second".to_owned()])
		.to_string(PostgresQueryBuilder);
	tx.execute(&register, vec![]).await.unwrap();
	let space = Uuid::new_v4();
	aidash_server::database::native::query("INSERT INTO scratch_spaces(id,tenant,node,name,creator,state,is_default,created_at,last_used_at) VALUES ($1,'acme',$2,'Node Scratch Space','','active',true,now(),now())")
		.bind(space).bind(&node).execute(&mut *tx).await.unwrap();
	let thread = Uuid::new_v4();
	// A separate Thread has no terminal Run for the composer to resume.
	let chat = Uuid::new_v4();
	let mut seeded_threads = [(thread, "Cell copy"), (chat, "Moved chat")];
	seeded_threads.sort_by_key(|(id, _)| *id);
	for (id, title) in seeded_threads {
		aidash_server::database::lock_order::execute_fresh_row(
			&mut *tx,
			aidash_server::database::lock_order::LockResource::Threads,
			aidash_server::database::lock_order::LockKey::Uuid(id),
			None,
			|insert| {
				insert
					.columns([
						"id",
						"tenant",
						"node",
						"scratch_space_id",
						"title",
						"created_by",
						"created_at",
						"revision",
					])
					.from_subquery(
						Query::select()
							.expr(Expr::value(id))
							.expr(Expr::value("acme"))
							.expr(Expr::value(node.as_str()))
							.expr(Expr::value(space))
							.expr(Expr::value(title))
							.expr(Expr::value("alice"))
							.expr(Expr::cust("now()"))
							.expr(Expr::value(0_i64))
							.to_owned(),
					);
			},
		)
		.await
		.unwrap();
	}
	// Mirror Store::record_thread_tenant_in for both directly seeded Threads.
	let mut owners = Query::insert();
	owners
		.into_table("authorization_threads")
		.columns(["thread_id", "tenant", "owner_subject"]);
	for id in [thread, chat] {
		owners.values_panic([Expr::value(id), Expr::value("acme"), Expr::value("alice")]);
	}
	tx.execute(&owners.to_string(PostgresQueryBuilder), vec![])
		.await
		.unwrap();
	let task = Uuid::new_v4();
	let run = Uuid::new_v4();
	let bank = Uuid::new_v4();
	let unit = Uuid::new_v4();
	let pending = aidash_domain::run_state::encode(
		&aidash_domain::run_state::RunState::Completed(aidash_domain::run_state::TerminalState {}),
		&aidash_domain::run_state::RecoveryState::default(),
	)
	.unwrap();
	aidash_server::database::lock_order::execute_fresh_row(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::Tasks,
		aidash_server::database::lock_order::LockKey::Uuid(task),
		None,
		|insert| {
			insert
				.columns([
					"id",
					"tenant",
					"thread_id",
					"title",
					"description",
					"status",
					"revision",
					"created_by",
				])
				.from_subquery(
					Query::select()
						.expr(Expr::value(task))
						.expr(Expr::value("acme"))
						.expr(Expr::value(thread))
						.expr(Expr::value("Finished"))
						.expr(Expr::value("Cell probe"))
						.expr(Expr::value("COMPLETED"))
						.expr(Expr::value(1_i64))
						.expr(Expr::value("alice"))
						.to_owned(),
				);
		},
	)
	.await
	.unwrap();
	aidash_server::database::lock_order::execute_fresh_row(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		aidash_server::database::lock_order::LockKey::Uuid(run),
		None,
		|insert| {
			insert
				.columns([
					"id",
					"tenant",
					"task_id",
					"thread_id",
					"node",
					"home_node",
					"agent_id",
					"agent_version",
					"phase",
					"pending",
					"revision",
				])
				.from_subquery(
					Query::select()
						.expr(Expr::value(run))
						.expr(Expr::value("acme"))
						.expr(Expr::value(task))
						.expr(Expr::value(thread))
						.expr(Expr::value(node.as_str()))
						.expr(Expr::value(format!("aidash://manage-fixture/{node}")))
						.expr(Expr::value("fixture"))
						.expr(Expr::value("1.0.0"))
						.expr(Expr::value("COMPLETED"))
						.expr(Expr::value(pending))
						.expr(Expr::value(1_i64))
						.to_owned(),
				);
		},
	)
	.await
	.unwrap();
	aidash_server::database::native::query("INSERT INTO thread_queue_limits (tenant,thread_id,queue,max_concurrency,why_limit,revision,updated_by,updated_at) VALUES ('acme',$1,'big',2,'Renderer quota',1,'alice',now())")
		.bind(thread).execute(&mut *tx).await.unwrap();
	// Cross the page boundary with identical first and second PK components.
	let mut queues = Query::insert();
	queues
		.into_table(Alias::new("thread_queue_limits"))
		.columns(
			[
				"tenant",
				"thread_id",
				"queue",
				"max_concurrency",
				"why_limit",
				"revision",
				"updated_by",
				"updated_at",
			]
			.map(Alias::new),
		);
	for index in 0..64 {
		queues
			.values_expr(
				[
					Expr::value("acme"),
					Expr::value(thread),
					Expr::value(format!("queue-{index:02}")),
					Expr::value(1_i64),
					Expr::value("Pagination"),
					Expr::value(1_i64),
					Expr::value("alice"),
					Expr::cust("now()"),
				]
				.map(Into::into)
				.to_vec(),
			)
			.unwrap();
	}
	tx.execute(&queues.to_string(PostgresQueryBuilder), vec![])
		.await
		.unwrap();
	aidash_server::database::lock_order::execute_fresh_row(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::MemoryBanks,
		aidash_server::database::lock_order::LockKey::Uuid(bank),
		None,
		|insert| {
			insert
				.columns(["id", "home", "tenant", "thread_id", "revision"])
				.from_subquery(
					Query::select()
						.expr(Expr::value(bank))
						.expr(Expr::value("aidash://manage-fixture"))
						.expr(Expr::value("acme"))
						.expr(Expr::value(thread))
						.expr(Expr::value(1_i64))
						.to_owned(),
				);
		},
	)
	.await
	.unwrap();
	aidash_server::database::lock_order::execute_fresh_row(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::MemoryDocuments,
		aidash_server::database::lock_order::LockKey::Uuid(unit),
		None,
		|insert| {
			insert
				.columns([
					"id",
					"tenant",
					"node",
					"scope_kind",
					"virtual_path",
					"doc_kind",
					"title",
					"body",
					"maturity",
					"verification",
					"revision",
					"revoked",
					"metadata",
					"created_at",
					"updated_at",
				])
				.from_subquery(
					Query::select()
						.expr(Expr::value(unit))
						.expr(Expr::value("acme"))
						.expr(Expr::value(node.as_str()))
						.expr(Expr::value("node"))
						.expr(Expr::value("notes/cellverification.md"))
						.expr(Expr::value("topic"))
						.expr(Expr::value("cellverification"))
						.expr(Expr::value("cellverification"))
						.expr(Expr::value("convention"))
						.expr(Expr::value("recorded"))
						.expr(Expr::value(1_i64))
						.expr(Expr::value(false))
						.expr(Expr::value(json!({})))
						.expr(Expr::cust("now()"))
						.expr(Expr::cust("now()"))
						.to_owned(),
				);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	let mut settings = settings::settings_for(&first_db.server_url);
	settings.deployment.id = "aidash://manage-fixture".into();
	settings.core.databases.insert(
		"cell_second".into(),
		settings::settings_for(&second_db.server_url).core.databases["default"].clone(),
	);
	let context = std::sync::Arc::new(reinhardt::test::fixtures::injection_context::default());
	let mut runtime = aidash_server::bootstrap::initialize(
		&context,
		&settings,
		BackendConnection::connect_postgres_with_pool_size(&first_db.server_url, Some(8))
			.await
			.unwrap(),
	)
	.await
	.unwrap();
	// The Cells share the API's blob store, isolated from other deployments.
	let mut profile = (*runtime.store.capabilities.0).clone();
	profile.storage = directory.join("blobs");
	profile.blob_storage = Default::default();
	runtime.store.capabilities = aidash_server::capabilities::Runtime::new(profile).unwrap();
	context.set_singleton(runtime.clone());
	let auth = aidash_server::authorization::Authorization {
		pool: runtime.store.pool.clone(),
	};
	let alice = auth
		.issue_credential("acme", "alice", 3600, "operator")
		.await
		.unwrap();
	let bob = auth
		.issue_credential("acme", "bob", 3600, "operator")
		.await
		.unwrap();
	let reader = auth
		.issue_credential("acme", "local-reader", 2 * 86400, "operator")
		.await
		.unwrap();
	let api = reinhardt::test::fixtures::server::test_server_guard(
		aidash_server::routes()
			.with_di_context(context.clone())
			.into_server(),
	)
	.await;
	let admin = moved_channel::administrator(&runtime, &context, &api.url).await;
	let base = format!("{}/api/threads/{chat}", api.url.trim_end_matches('/'));
	let client = reqwest::Client::new();
	let post = |content: &str| {
		client
			.post(format!("{base}/channel-messages"))
			.bearer_auth(&alice.token)
			.json(&json!({"content":content, "idempotency_key":Uuid::new_v4()}))
	};
	let history = |token: &str| {
		client
			.get(format!("{base}/message-history"))
			.bearer_auth(token)
	};
	let before = post("before cutover")
		.send()
		.await
		.unwrap()
		.error_for_status()
		.unwrap()
		.json::<serde_json::Value>()
		.await
		.unwrap()["message"]["id"]
		.clone();
	assert!(before.is_string());

	let command = |action: &str| {
		let mut cmd = deployment_command(&first_db.owner_url, directory);
		cmd.args([
			action, "--tenant", "acme", "--node", &node, "--source", "default", "--target",
			"second",
		]);
		if matches!(action, "stage-node-copy" | "move-node") {
			cmd.arg("--writers-fenced");
		}
		cmd
	};
	for action in ["stage-node-copy", "stage-node-copy", "check-node-copy"] {
		let output = command(action).output().await.unwrap();
		assert!(
			output.status.success(),
			"{}",
			String::from_utf8_lossy(&output.stderr)
		);
		let report: Vec<serde_json::Value> = String::from_utf8(output.stdout)
			.unwrap()
			.lines()
			.filter_map(|line| serde_json::from_str(line).ok())
			.collect();
		for table in [
			"threads",
			"tasks",
			"task_executions",
			"run_activations",
			"thread_queue_limits",
			"memory_documents",
		] {
			let entry = report.iter().find(|entry| entry["table"] == table).unwrap();
			assert_eq!(
				entry["source"]["rows"],
				match table {
					"thread_queue_limits" => 65,
					"threads" => 2,
					_ => 1,
				},
				"{table}"
			);
			assert_eq!(entry["source"], entry["target"], "{table}");
		}
	}
	let mut tx = aidash_server::database::scope::begin_fixture_deployment(&pool)
		.await
		.unwrap();
	sqlx::query("SET LOCAL enable_seqscan = off")
		.execute(&mut *tx)
		.await
		.unwrap();
	let search = "SELECT id FROM memory_documents WHERE body &@ 'cellverification' OR title &@ 'cellverification'";
	let plan: Vec<String> = sqlx::query_scalar(&format!("EXPLAIN {search}"))
		.fetch_all(&mut *tx)
		.await
		.unwrap();
	assert!(
		plan.iter()
			.any(|line| line.contains("memory_documents_full_text")),
		"{plan:?}"
	);
	let found: Vec<Uuid> = sqlx::query_scalar(search)
		.fetch_all(&mut *tx)
		.await
		.unwrap();
	assert_eq!(found, [unit]);
	let placement: (String, Uuid) =
		sqlx::query_as("SELECT node, card_id FROM task_executions WHERE id=$1")
			.bind(run)
			.fetch_one(&mut *tx)
			.await
			.unwrap();
	assert_eq!(placement, (node.clone(), thread));
	tx.rollback().await.unwrap();
	// Write to the moved Thread in a transaction of its own.
	let rename = async |db: &PgPool, commit: bool| {
		let mut tx = aidash_server::database::native::Pool::from(db.clone())
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
		let changed = aidash_server::database::lock_order::execute_update_for_mode(
			&mut *tx,
			aidash_server::database::lock_order::LockResource::Threads,
			vec![aidash_server::database::lock_order::LockKey::Uuid(thread)],
			aidash_server::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value("title", "changed")
					.and_where(Expr::col("id").eq(Expr::value(thread)));
			},
		)
		.await;
		if commit {
			tx.commit().await.unwrap();
		} else {
			tx.rollback().await.unwrap();
		}
		changed
	};
	// A staged destination cannot accept a local writer.
	let error = rename(&pool, false).await.unwrap_err();
	assert!(error.has_database_code("55000"), "{error:?}");
	let mut tx = aidash_server::database::native::Pool::from(source_pool.clone())
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	let changed = aidash_server::database::lock_order::execute_update_for_mode(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::Threads,
		vec![aidash_server::database::lock_order::LockKey::Uuid(thread)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value("title", "changed")
				.and_where(Expr::col("id").eq(Expr::value(thread)));
		},
	)
	.await
	.unwrap();
	assert_eq!(changed, 1);
	// The final snapshot must also remove a whole table of staged rows.
	let drop_queues = Query::delete()
		.from_table(Alias::new("thread_queue_limits"))
		.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
		.to_string(PostgresQueryBuilder);
	assert_eq!(
		tx.execute(&drop_queues, vec![])
			.await
			.unwrap()
			.rows_affected,
		65
	);
	tx.commit().await.unwrap();
	let check = command("check-node-copy").output().await.unwrap();
	assert!(!check.status.success());
	assert!(String::from_utf8_lossy(&check.stderr).contains("Node copy differs"));
	// Stop exactly at the Directory commit, after both durable fences.
	// PostgreSQL trigger DDL has no Reinhardt schema operation.
	for ddl in [
		"CREATE FUNCTION interrupt_switch() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'interrupt switch'; END $$",
		"CREATE TRIGGER interrupt_switch BEFORE UPDATE OF cell ON node_names FOR EACH ROW EXECUTE FUNCTION interrupt_switch()",
	] {
		sqlx::query(ddl).execute(&source_pool).await.unwrap();
	}
	let interrupted = command("move-node").output().await.unwrap();
	assert!(!interrupted.status.success());
	let stderr = String::from_utf8_lossy(&interrupted.stderr);
	assert!(stderr.contains("interrupt switch"), "{stderr}");
	let locate = Query::select()
		.column(Alias::new("cell"))
		.from(Alias::new("node_names"))
		.and_where(Expr::col("name").eq(node.clone()))
		.to_string(PostgresQueryBuilder);
	assert_eq!(
		sqlx::query_scalar::<_, String>(&locate)
			.fetch_one(&source_pool)
			.await
			.unwrap(),
		"default"
	);
	for db in [&source_pool, &pool] {
		let error = rename(db, false).await.unwrap_err();
		assert!(error.has_database_code("55000"), "{error:?}");
	}
	sqlx::query("DROP TRIGGER interrupt_switch ON node_names")
		.execute(&source_pool)
		.await
		.unwrap();
	// Crash after the Directory commit, before the destination can serve.
	// Reinhardt cannot express a PostgreSQL row trigger that injects a fault.
	let interrupt_activation = async |db: &PgPool| {
		for ddl in [
			"CREATE FUNCTION interrupt_activation() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'interrupt activation'; END $$",
			"CREATE TRIGGER interrupt_activation BEFORE UPDATE OF phase ON cell_node_copies FOR EACH ROW WHEN (NEW.phase = 'active') EXECUTE FUNCTION interrupt_activation()",
		] {
			sqlx::query(ddl).execute(db).await.unwrap();
		}
	};
	interrupt_activation(&pool).await;
	let crashed = command("move-node").output().await.unwrap();
	assert!(!crashed.status.success());
	let stderr = String::from_utf8_lossy(&crashed.stderr);
	assert!(stderr.contains("interrupt activation"), "{stderr}");
	assert_eq!(
		sqlx::query_scalar::<_, String>(&locate)
			.fetch_one(&source_pool)
			.await
			.unwrap(),
		"second"
	);
	for db in [&source_pool, &pool] {
		let error = rename(db, false).await.unwrap_err();
		assert!(error.has_database_code("55000"), "{error:?}");
	}
	sqlx::query("DROP TRIGGER interrupt_activation ON cell_node_copies")
		.execute(&pool)
		.await
		.unwrap();
	for action in ["move-node", "check-node-copy", "move-node"] {
		let result = command(action).output().await.unwrap();
		assert!(
			result.status.success(),
			"{}",
			String::from_utf8_lossy(&result.stderr)
		);
	}
	assert_eq!(
		sqlx::query_scalar::<_, String>(&locate)
			.fetch_one(&source_pool)
			.await
			.unwrap(),
		"second"
	);
	let read = Query::select()
		.column(Alias::new("title"))
		.from(Alias::new("threads"))
		.and_where(Expr::col("id").eq(Expr::value(thread)))
		.to_string(PostgresQueryBuilder);
	let allowed = Query::select()
		.expr(Expr::cust_with_values(
			"public.aidash_node_writable(?, ?)",
			[Expr::value("acme"), Expr::value(node.clone())],
		))
		.to_string(PostgresQueryBuilder);
	// The destination must be able to audit an authorization decision
	// under the exact policy it received, including after repeated moves.
	let audit_snapshot = Query::select()
		.column(("r", "document"))
		.from_as("authorization_revisions", "r")
		.inner_join(
			"authorization_bundles",
			Expr::col(("r", "tenant"))
				.equals(("authorization_bundles", "tenant"))
				.and(Expr::col(("r", "revision")).equals(("authorization_bundles", "revision"))),
		)
		.and_where(Expr::col(("r", "tenant")).eq("acme"))
		.to_string(PostgresQueryBuilder);
	let mut verified = aidash_server::database::scope::begin_fixture_deployment(&pool)
		.await
		.unwrap();
	let audited: serde_json::Value = sqlx::query_scalar(&audit_snapshot)
		.fetch_one(&mut *verified)
		.await
		.unwrap();
	assert_eq!(audited["subjects"]["local-reader"]["node"], node);
	verified.commit().await.unwrap();
	// A live copy of the first credential remains on the fenced source.
	// The second credential must only exist on the destination.
	let (issued, token) = moved_channel::issue(&admin, &source_pool).await;
	for bearer in [&reader.token, &token] {
		history(bearer)
			.send()
			.await
			.unwrap()
			.error_for_status()
			.unwrap();
	}
	// Shortening must include destination-only credentials and skip the
	// original, long-lived copy protected by the source write fence.
	let expired = moved_channel::shorten_at_destination(&admin, &source_pool, &pool).await;
	let rejection = history(&expired).send().await.unwrap();
	assert_eq!(rejection.status(), 401);
	assert_eq!(
		rejection.json::<serde_json::Value>().await.unwrap()["reason"],
		"expired"
	);
	history(&reader.token)
		.send()
		.await
		.unwrap()
		.error_for_status()
		.unwrap();
	moved_channel::revoke(&admin, reader.credential.id).await;
	assert_eq!(
		history(&reader.token)
			.send()
			.await
			.unwrap()
			.status()
			.as_u16(),
		401
	);
	moved_channel::assert_active(&admin, issued, reader.credential.id).await;
	let renewal = command("move-node").output().await.unwrap();
	assert!(
		renewal.status.success(),
		"{}",
		String::from_utf8_lossy(&renewal.stderr)
	);
	// The test server runs without the API supervisor. Keep its normal
	// five-second policy lease alive while the host command starts. Stop
	// polling before move-node takes the same receipt for renewal.
	let host_token = tokio::select! {
		token = moved_channel::host_issue(&first_db.server_url, &second_db.server_url, &source_pool) => token,
		result = aidash_server::bootstrap::follow_cell_policy(runtime.store.clone()) => {
			panic!("Cell policy follower stopped: {result:?}")
		}
	};
	history(&host_token)
		.send()
		.await
		.unwrap()
		.error_for_status()
		.unwrap();
	// TUS lives at home. Its authorized consumer is now on the second Cell.
	let file = moved_channel::Attachment {
		client: &client,
		url: api.url.trim_end_matches('/'),
		chat,
		upload: moved_channel::upload(&api.url, &alice.token).await,
		token: &alice.token,
	};
	let renewed = command("move-node").output().await.unwrap();
	assert!(
		renewed.status.success(),
		"{}",
		String::from_utf8_lossy(&renewed.stderr)
	);
	let attachment = file.publish(&bob.token, thread).await;
	file.verify(&pool, attachment).await;
	// A destination-only credential must authorize the entire TUS exchange
	// on the original database, including replay of the attachment claim.
	let node_file = moved_channel::Attachment {
		client: &client,
		url: api.url.trim_end_matches('/'),
		chat,
		upload: moved_channel::upload(&api.url, &token).await,
		token: &token,
	};
	let renewal = command("move-node").output().await.unwrap();
	assert!(
		renewal.status.success(),
		"{}",
		String::from_utf8_lossy(&renewal.stderr)
	);
	let node_attachment = node_file.publish(&alice.token, thread).await;
	assert_ne!(attachment, node_attachment);
	node_file.verify(&pool, node_attachment).await;
	let fresh = command("move-node").output().await.unwrap();
	assert!(
		fresh.status.success(),
		"{}",
		String::from_utf8_lossy(&fresh.stderr)
	);
	let after = post("after cutover")
		.send()
		.await
		.unwrap()
		.error_for_status()
		.unwrap()
		.json::<serde_json::Value>()
		.await
		.unwrap()["message"]["id"]
		.clone();
	assert!(after.is_string());
	assert_ne!(after, before);
	let page = history(&alice.token)
		.send()
		.await
		.unwrap()
		.error_for_status()
		.unwrap()
		.json::<serde_json::Value>()
		.await
		.unwrap();
	for expected in [&before, &after] {
		assert!(
			page["messages"]
				.as_array()
				.unwrap()
				.iter()
				.any(|entry| &entry["message"]["id"] == expected),
			"{page}"
		);
	}
	let mut tx = aidash_server::database::scope::begin_fixture_deployment(&pool)
		.await
		.unwrap();
	let copied_queue = Query::select()
		.column(Alias::new("queue"))
		.from(Alias::new("thread_queue_limits"))
		.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
		.limit(1)
		.to_string(PostgresQueryBuilder);
	assert!(
		sqlx::query(&copied_queue)
			.fetch_optional(&mut *tx)
			.await
			.unwrap()
			.is_none()
	);
	assert!(
		sqlx::query_scalar::<_, bool>(&allowed)
			.fetch_one(&mut *tx)
			.await
			.unwrap()
	);
	tokio::time::sleep(std::time::Duration::from_millis(5100)).await;
	assert_eq!(
		sqlx::query_scalar::<_, String>(&read)
			.fetch_one(&mut *tx)
			.await
			.unwrap(),
		"changed"
	);
	assert!(
		!sqlx::query_scalar::<_, bool>(&allowed)
			.fetch_one(&mut *tx)
			.await
			.unwrap()
	);
	tx.rollback().await.unwrap();
	let error = rename(&pool, false).await.unwrap_err();
	assert!(error.has_database_code("55000"), "{error:?}");
	// Keep the Directory live while home is unavailable. A Node credential
	// can be checked against the active copy. A home-only user cannot.
	let offline = Query::insert()
		.into_table(Alias::new("cell_directory_cells"))
		.columns([Alias::new("name")])
		.values_panic(["offline"])
		.to_string(PostgresQueryBuilder);
	sqlx::query(&offline).execute(&source_pool).await.unwrap();
	let set_home = async |cell: &str| {
		let mut tx = aidash_server::database::scope::begin_fixture_deployment(&source_pool)
			.await
			.unwrap();
		let query = Query::update()
			.table(Alias::new("tenants"))
			.value("home_cell", cell.to_owned())
			.and_where(Expr::col("name").eq("acme"))
			.to_string(PostgresQueryBuilder);
		assert_eq!(
			sqlx::query(&query)
				.execute(&mut *tx)
				.await
				.unwrap()
				.rows_affected(),
			1
		);
		tx.commit().await.unwrap();
	};
	set_home("offline").await;
	assert_eq!(
		history(&reader.token)
			.send()
			.await
			.unwrap()
			.status()
			.as_u16(),
		401
	);
	let page = history(&token)
		.send()
		.await
		.unwrap()
		.error_for_status()
		.unwrap()
		.json::<serde_json::Value>()
		.await
		.unwrap();
	assert!(
		page["messages"]
			.as_array()
			.unwrap()
			.iter()
			.any(|entry| entry["message"]["id"] == after),
		"{page}"
	);
	let offline_history = history(&alice.token).send().await.unwrap();
	assert_eq!(offline_history.status().as_u16(), 503);
	assert_eq!(offline_history.headers()["retry-after"], "1");
	assert_eq!(
		offline_history.json::<serde_json::Value>().await.unwrap(),
		serde_json::json!({"error": "service temporarily unavailable; retry"})
	);
	assert_eq!(
		post("blocked during outage")
			.send()
			.await
			.unwrap()
			.status()
			.as_u16(),
		503
	);
	set_home("default").await;
	let instructions = Query::insert()
		.into_table(Alias::new("tenant_instructions"))
		.columns(["tenant", "text", "revision", "updated_at", "updated_by"].map(Alias::new))
		.values_expr(
			[
				Expr::value("acme"),
				Expr::value("Changed at home"),
				Expr::value(1_i64),
				Expr::cust("now()"),
				Expr::value("alice"),
			]
			.map(Into::into)
			.to_vec(),
		)
		.unwrap()
		.to_string(PostgresQueryBuilder);
	let mut tx = aidash_server::database::scope::begin_fixture_deployment(&source_pool)
		.await
		.unwrap();
	sqlx::query(&instructions).execute(&mut *tx).await.unwrap();
	tx.commit().await.unwrap();
	let resumed = command("move-node").output().await.unwrap();
	assert!(
		resumed.status.success(),
		"{}",
		String::from_utf8_lossy(&resumed.stderr)
	);
	let mut tx = aidash_server::database::scope::begin_fixture_deployment(&pool)
		.await
		.unwrap();
	let mirror = Query::select()
		.column(Alias::new("text"))
		.from(Alias::new("tenant_instructions"))
		.and_where(Expr::col("tenant").eq("acme"))
		.to_string(PostgresQueryBuilder);
	assert_eq!(
		sqlx::query_scalar::<_, String>(&mirror)
			.fetch_one(&mut *tx)
			.await
			.unwrap(),
		"Changed at home"
	);
	tx.rollback().await.unwrap();
	assert_eq!(rename(&pool, true).await.unwrap(), 1);
	// This unrelated Cell has no configured endpoint and sorts before
	// "second". The owner of the destination-only credential is still live.
	let unrelated = Query::insert()
		.into_table("node_names")
		.columns(["name", "tenant", "created_at", "cell"])
		.values_panic([
			Expr::value(aidash_domain::nodes::NodeName::derived("unavailable").to_string()),
			Expr::value("acme"),
			Expr::value(chrono::Utc::now()),
			Expr::value("offline"),
		])
		.to_string(PostgresQueryBuilder);
	let mut tx = aidash_server::database::scope::begin_fixture_deployment(&source_pool)
		.await
		.unwrap();
	sqlx::query(&unrelated).execute(&mut *tx).await.unwrap();
	tx.commit().await.unwrap();
	moved_channel::unavailable_owner_blocks_reduction(&admin).await;
	moved_channel::revoke(&admin, issued).await;
	node_file.revoked().await;
	assert_eq!(history(&token).send().await.unwrap().status().as_u16(), 401);
	// Return to the retired home, then replay both the current and stale requests.
	let back = |action: &str| {
		let mut cmd = deployment_command(&first_db.owner_url, directory);
		cmd.args([
			action,
			"--tenant",
			"acme",
			"--node",
			&node,
			"--source",
			"second",
			"--target",
			"default",
			"--generation",
			"1",
			"--writers-fenced",
		]);
		cmd
	};
	interrupt_activation(&source_pool).await;
	let staged = back("stage-node-copy").output().await.unwrap();
	assert!(
		staged.status.success(),
		"{}",
		String::from_utf8_lossy(&staged.stderr)
	);
	let interrupted = back("move-node").output().await.unwrap();
	assert!(!interrupted.status.success());
	let stderr = String::from_utf8_lossy(&interrupted.stderr);
	assert!(stderr.contains("interrupt activation"), "{stderr}");
	assert_eq!(
		history(&alice.token)
			.send()
			.await
			.unwrap()
			.status()
			.as_u16(),
		503
	);
	sqlx::query("DROP TRIGGER interrupt_activation ON cell_node_copies")
		.execute(&source_pool)
		.await
		.unwrap();
	for _ in 0..2 {
		let result = back("move-node").output().await.unwrap();
		assert!(
			result.status.success(),
			"{}",
			String::from_utf8_lossy(&result.stderr)
		);
	}
	for stale in ["move-node", "stage-node-copy"] {
		let result = command(stale).output().await.unwrap();
		assert!(!result.status.success());
		assert!(String::from_utf8_lossy(&result.stderr).contains("generation"));
	}
	assert_eq!(
		sqlx::query_scalar::<_, String>(&locate)
			.fetch_one(&source_pool)
			.await
			.unwrap(),
		"default"
	);
	tokio::time::sleep(std::time::Duration::from_millis(5100)).await;
	let page = history(&alice.token)
		.send()
		.await
		.unwrap()
		.error_for_status()
		.unwrap()
		.json::<serde_json::Value>()
		.await
		.unwrap();
	assert!(
		page["messages"]
			.as_array()
			.unwrap()
			.iter()
			.any(|entry| entry["message"]["id"] == after)
	);
	for bearer in [&reader.token, &token] {
		assert_eq!(history(bearer).send().await.unwrap().status().as_u16(), 401);
	}
	file.verify(&source_pool, attachment).await;
	history(&host_token)
		.send()
		.await
		.unwrap()
		.error_for_status()
		.unwrap();
	post("back at home")
		.send()
		.await
		.unwrap()
		.error_for_status()
		.unwrap();
	for (db, owned) in [(&source_pool, true), (&pool, false)] {
		let mut tx = aidash_server::database::scope::begin_fixture_deployment(db)
			.await
			.unwrap();
		assert_eq!(
			sqlx::query_scalar::<_, bool>(&allowed)
				.fetch_one(&mut *tx)
				.await
				.unwrap(),
			owned
		);
		tx.rollback().await.unwrap();
		if owned {
			assert_eq!(rename(db, false).await.unwrap(), 1);
		}
	}
	sqlx::query("INSERT INTO cell_directory_cells VALUES ('east-1')")
		.execute(&pool)
		.await
		.unwrap();
	for invalid in ["", "Upper", "a.b", "-east", "east-", &"a".repeat(64)] {
		let error = sqlx::query("INSERT INTO cell_directory_cells VALUES ($1)")
			.bind(invalid)
			.execute(&pool)
			.await
			.unwrap_err();
		assert_eq!(
			error.as_database_error().unwrap().code().as_deref(),
			Some("23514")
		);
	}
	let rename = sqlx::query("UPDATE cell_directory_cells SET name='west-1' WHERE name='east-1'")
		.execute(&pool)
		.await
		.unwrap_err();
	assert_eq!(
		rename.as_database_error().unwrap().code().as_deref(),
		Some("23514")
	);
	let removed = sqlx::query(
		"DELETE FROM reinhardt_migrations WHERE app='identity' AND name='0157_cell_names'",
	)
	.execute(&pool)
	.await
	.unwrap();
	assert_eq!(removed.rows_affected(), 1);
	let mut server = deployment_command(&first_db.owner_url, directory);
	let log_path = directory.join("issuer-before-ready.log");
	let diagnostics = std::fs::File::create(&log_path).unwrap();
	let mut child = server
		.arg("server")
		.env("RUST_LOG", "warn")
		.stdout(diagnostics.try_clone().unwrap())
		.stderr(diagnostics)
		.spawn()
		.unwrap();
	tokio::time::timeout(Duration::from_secs(60), async {
		loop {
			let log = std::fs::read_to_string(&log_path).unwrap();
			assert!(child.try_wait().unwrap().is_none(), "issuer exited: {log}");
			if log.contains("cell_second") && log.contains("1 migrations are not applied") {
				break;
			}
			tokio::time::sleep(Duration::from_millis(100)).await;
		}
	})
	.await
	.expect("issuer stays available while reporting the lagging Cell");
	child.kill().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn makemigrations_writes_only_to_the_requested_directory(
	#[future] fresh_database: MigrationFixture,
) {
	// Arrange
	let fixture = fresh_database.await;
	let destination = fixture.directory.path().join("generated migrations");
	let mut command = deployment_command(&fixture.url, fixture.directory.path());
	let bin = fixture.directory.path().join("src/bin");
	std::fs::create_dir_all(&bin).unwrap();
	std::fs::copy(
		PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/bin/manage.rs"),
		bin.join("manage.rs"),
	)
	.unwrap();
	command
		.args([
			"makemigrations",
			"execution",
			"--empty",
			"--name",
			"output_probe",
			"--migration-dir",
		])
		.arg(&destination)
		.stdin(Stdio::null());
	// Act
	let output = tokio::time::timeout(Duration::from_secs(35), command.output())
		.await
		.expect("empty migration generation must complete")
		.unwrap();
	// Assert
	assert!(
		output.status.success(),
		"{}\n{}",
		String::from_utf8_lossy(&output.stdout),
		String::from_utf8_lossy(&output.stderr)
	);
	let generated = FilesystemSource::new(&destination)
		.all_migrations()
		.await
		.unwrap();
	assert_eq!(generated.len(), 1);
	assert_eq!(generated[0].app_label, "execution");
	assert_eq!(generated[0].name, "0001_output_probe");
	assert!(generated[0].operations.is_empty());
	let original = FilesystemSource::new(fixture.directory.path().join("migrations"))
		.all_migrations()
		.await
		.unwrap();
	assert!(
		original
			.iter()
			.all(|migration| !migration.name.contains("output_probe"))
	);
}

fn single_app_head(migrations: &[Migration], app: &str) -> String {
	let key = |m: &Migration| (m.app_label.clone(), m.name.clone());
	let by_key = migrations
		.iter()
		.map(|m| (key(m), m))
		.collect::<BTreeMap<_, _>>();
	let mut ancestors: BTreeMap<(String, String), BTreeSet<(String, String)>> = Default::default();
	for migration in migrations {
		let mut seen = BTreeSet::new();
		let mut stack = migration.dependencies.clone();
		while let Some(dependency) = stack.pop() {
			if seen.insert(dependency.clone())
				&& let Some(parent) = by_key.get(&dependency)
			{
				stack.extend(parent.dependencies.iter().cloned());
			}
		}
		ancestors.insert(key(migration), seen);
	}
	let heads = migrations
		.iter()
		.filter(|m| m.app_label == app)
		.filter(|m| {
			!migrations
				.iter()
				.any(|later| later.app_label == app && ancestors[&key(later)].contains(&key(m)))
		})
		.map(|m| m.name.clone())
		.collect::<Vec<_>>();
	assert_eq!(
		heads.len(),
		1,
		"app {app} must have a single linear migration head, got {heads:?}"
	);
	heads[0].clone()
}

fn next_migration_prefix(migrations: &[Migration], app: &str) -> u32 {
	migrations
		.iter()
		.filter(|m| m.app_label == app)
		.map(|m| m.name[..4].parse::<u32>().unwrap())
		.max()
		.unwrap()
		+ 1
}

#[rstest]
#[tokio::test]
async fn generation_with_existing_sql_assets_preserves_history_and_dependency(
	#[future] fresh_database: MigrationFixture,
) {
	// Arrange: generate against the deployed baseline without modifying its files.
	let fixture = fresh_database.await;
	let mut command = deployment_command(&fixture.url, fixture.directory.path());
	let history = fixture
		.directory
		.path()
		.join("migrations/execution/0002_tables.rs");
	let original = std::fs::read(&history).unwrap();
	let bin = fixture.directory.path().join("src/bin");
	std::fs::create_dir_all(&bin).unwrap();
	std::fs::copy(
		PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/bin/manage.rs"),
		bin.join("manage.rs"),
	)
	.unwrap();
	command.args([
		"makemigrations",
		"execution",
		"--empty",
		"--name",
		"policy_probe",
	]);
	let before_migrations = FilesystemSource::new(fixture.directory.path().join("migrations"))
		.all_migrations()
		.await
		.unwrap();
	let execution_head = single_app_head(&before_migrations, "execution");
	let expected_probe = format!(
		"{:04}_policy_probe",
		next_migration_prefix(&before_migrations, "execution")
	);
	// Act
	let output = command.output().await.unwrap();
	// Assert
	assert!(
		output.status.success(),
		"{}\n{}",
		String::from_utf8_lossy(&output.stdout),
		String::from_utf8_lossy(&output.stderr)
	);
	assert_eq!(std::fs::read(history).unwrap(), original);
	let generated = FilesystemSource::new(fixture.directory.path().join("migrations"))
		.get_migration("execution", &expected_probe)
		.await
		.unwrap();
	assert_eq!(
		generated.dependencies,
		vec![("execution".to_owned(), execution_head)]
	);
	assert!(generated.operations.is_empty());
}

#[rstest]
#[tokio::test]
async fn run_created_at_backfills_last_update_and_remains_fixed_on_later_updates(
	#[future] fresh_database: MigrationFixture,
) {
	let fixture = fresh_database.await;
	fixture
		.migrate_before_goals(&[
			("execution", "0090_run_created_at"),
			("execution", "0091_bounded_read_indexes"),
			("execution", "0092_reference_embedding_usage"),
			("execution", "0093_reference_embedding_usage_state"),
			("execution", "0094_subnodes"),
			("execution", "0095_subnodes_row_level_security"),
			("execution", "0096_subnodes_state"),
			// Provider predecessor migrations also follow the excluded Subnode history.
			("execution", "0097_provider_tool_usage"),
			("execution", "0098_provider_container"),
			// PR #502 Node migrations follow the provider history.
			("execution", "0099_runner_allocation_journals"),
			("execution", "0100_node_cancellation_jobs"),
			("execution", "0101_node_cancellation_jobs_state"),
			(
				"execution",
				"0102_node_cancellation_jobs_row_level_security",
			),
			("execution", "0103_session_area_lifetime"),
			("execution", "0104_session_area_lifetime_state"),
			("execution", "0105_node_lifetime_merge"),
			("execution", "0106_node_research_merge"),
			("execution", "0107_node_plugin_merge"),
			("execution", "0108_node_preview_merge"),
			("execution", "0109_scope_egress"),
			("execution", "0110_scope_egress_row_level_security"),
			("execution", "0111_scope_egress_state"),
			("execution", "0112_content_blobs"),
			("execution", "0113_content_object_references"),
			("execution", "0114_content_object_state"),
			("execution", "0115_blob_reservations"),
			("execution", "0116_blob_reservations_state"),
			("execution", "0117_blob_receipt_references"),
			("execution", "0118_blob_uploads"),
			("execution", "0119_egress_request_times"),
			("execution", "0120_event_waits"),
			("execution", "0121_invocation_refused"),
			("execution", "0122_invocation_refused_state"),
			("execution", "0123_remove_compaction_decision_storage"),
			("execution", "0124_remove_compaction_decision_storage_state"),
			("execution", "0125_remove_generated_compaction"),
			("execution", "0126_remove_generated_compaction_state"),
			("execution", "0127_remove_generated_summary"),
			("execution", "0128_remove_generated_summary_state"),
			("execution", "0129_host_connection_limits"),
			("execution", "0130_scope_refusals"),
			("execution", "0131_scope_refusals_state"),
			("execution", "0132_generation_scheduled"),
			("execution", "0133_egress_run_revocations"),
			("execution", "0134_egress_run_revocations_rls"),
			("execution", "0135_agent_plugin_data"),
			("execution", "0136_agent_plugin_data_rls"),
			("execution", "0137_agent_plugin_data_state"),
			("execution", "0138_remove_legacy_egress_tokens"),
			("execution", "0139_remove_legacy_egress_tokens_state"),
			("execution", "0140_live_preview_unconfirmed"),
			("execution", "0141_remove_research"),
			("execution", "0142_remove_research_state"),
			("execution", "0143_subnode_caps_removed"),
			("execution", "0144_subnode_caps_removed_state"),
			("execution", "0145_stints"),
			("execution", "0146_stints_row_level_security"),
			("execution", "0147_unscheduled_generations"),
			("workspaces", "0049_threads"),
			("workspaces", "0050_threads_state"),
			("workspaces", "0060_duty_template"),
			("workspaces", "0061_duty_template_check"),
			("workspaces", "0062_task_duty_script"),
			("workspaces", "0063_duty_deliveries"),
			("workspaces", "0064_duty_deliveries_row_level_security"),
			("workspaces", "0065_duty_pending_events"),
			("workspaces", "0066_deleted_duty_flow_ancestry"),
			("workspaces", "0067_task_duty_start"),
			("workspaces", "0068_task_models"),
			("workspaces", "0071_node_scratch_spaces"),
			("workspaces", "0072_default_scratch_index"),
			("workspaces", "0073_thread_scratch_wipes"),
			("workspaces", "0074_conducted_threads"),
			("workspaces", "0075_thread_card_number_index"),
			("workspaces", "0076_thread_topology"),
			("workspaces", "0077_nested_threads"),
			("workspaces", "0078_saved_topology"),
			("workspaces", "0079_duty_topology"),
			("workspaces", "0080_duty_team_choice"),
			("workspaces", "0081_node_handoffs"),
			("workspaces", "0082_nested_threads_state"),
			("workspaces", "0083_thread_root_failed_at"),
			("workspaces", "0084_duty_scratch_space"),
			("workspaces", "0085_conducted_task_plan"),
			("workspaces", "0086_duty_plan_waits"),
			("workspaces", "0087_task_plan_revisions"),
			("workspaces", "0088_node_handoff_cards"),
			("workspaces", "0089_task_plan_node_stops"),
			("workspaces", "0090_nested_task_plan_threads"),
			("workspaces", "0091_thread_queue_limits"),
			("workspaces", "0092_thread_queue_limits_row_level_security"),
			("workspaces", "0093_duty_scratch_space_halt"),
			("workspaces", "0094_task_work_queue_item"),
			("workspaces", "0095_drop_unreadable_topologies"),
			("workspaces", "0096_external_agent_findings_requirements"),
			("workspaces", "0097_playbooks"),
			("workspaces", "0098_duty_playbook_halt"),
			("workspaces", "0136_webhook_secret_version"),
			("workspaces", "0137_merge_webhook_secrets_and_findings"),
			("workspaces", "0138_webhook_secret_deletions"),
			("workspaces", "0139_durable_event_intake"),
			("workspaces", "0140_durable_event_intake_checks"),
			("workspaces", "0141_tenant_references"),
			("workspaces", "0074_task_outcome"),
			("workspaces", "0075_model_relations"),
			("workspaces", "0076_task_directive_requirements"),
			("workspaces", "0142_merge_topology_and_model_relations"),
			(
				"workspaces",
				"0143_merge_topology_and_task_directive_requirements",
			),
			("workspaces", "0144_thread_card_relation"),
			("workspaces", "0145_drop_task_plan_node_stops"),
			("workspaces", "0146_scratch_space_heartbeats"),
			("workspaces", "0147_collections"),
			("workspaces", "0148_collections_row_level_security"),
			("workspaces", "0149_collections_state"),
			("workspaces", "0150_app_aidash_data"),
			("workspaces", "0151_app_aidash_data_row_level_security"),
			("workspaces", "0152_app_aidash_data_state"),
			("workspaces", "0153_merge_heartbeats_and_app_data"),
			("workspaces", "0154_task_abandoned_by_run"),
			("workspaces", "0155_deliverable_lineage_taint"),
			("workspaces", "0156_queue_limit_tombstones"),
			("workspaces", "0157_task_updated_at"),
			("execution", "0148_threads"),
			("execution", "0149_threads_state"),
			("execution", "0150_task_executions"),
			("execution", "0151_task_executions_state"),
			("execution", "0152_stint_leases"),
			("execution", "0153_area_queue_sleep"),
			("execution", "0154_worker_stints"),
			("execution", "0155_model_calls"),
			("execution", "0156_model_call_state"),
			("execution", "0157_stdio_session_recheck"),
			("execution", "0160_stdio_session_model_state"),
			("execution", "0161_generation_subnode_cleanup"),
			("execution", "0162_scope_host_debits"),
			("execution", "0163_scope_host_debit_state"),
			("execution", "0164_model_call_recovery"),
			("execution", "0165_background_time_limit"),
			("execution", "0166_scope_connection_debits"),
			("execution", "0167_activation_stream_position"),
			("execution", "0168_activation_stream_model_state"),
			("execution", "0169_auxiliary_dispatch_deployment"),
			("execution", "0170_setting_requests"),
			("execution", "0171_setting_requests_state"),
			("execution", "0172_artifact_file_retention"),
			("execution", "0185_handover_previews"),
			("execution", "0186_handover_previews_state"),
			("execution", "0187_plugin_data_file_count"),
			("execution", "0197_unorder_runs"),
			("execution", "0198_unordered_run_bindings"),
			("execution", "0199_unpin_live_previews"),
			("execution", "0200_detach_run_area_bindings"),
			("execution", "0201_retire_area_holds"),
			("execution", "0202_tus_uploads"),
			("execution", "0203_tus_upload_model_state"),
			("execution", "0204_drive_copy_contract"),
			("execution", "0205_capacity_limits"),
			("execution", "0206_capacity_limits_state"),
			("execution", "0207_dependency_outages"),
			("execution", "0208_dependency_outages_state"),
			("execution", "0220_drive_read_dependencies"),
			("execution", "0221_drive_read_dependencies_state"),
			("execution", "0225_task_execution_pods"),
			("execution", "0226_task_execution_pod_state"),
			("execution", "0235_task_layer_fold"),
			("execution", "0236_task_layer_fold_state"),
			("execution", "0237_completion_fold_leftovers"),
			("execution", "0238_completion_fold_leftovers_state"),
			("execution", "0209_reopen_judge"),
			("execution", "0210_conducted_members"),
			("execution", "0211_question_recipient"),
			("execution", "0212_conducted_members_state"),
			("execution", "0213_addressed_question_run_scope"),
			("execution", "0239_merge_topology_and_task_layers"),
			("execution", "0239_completion_attachment_limits"),
			("execution", "0240_generation_actual_usage"),
			("execution", "0241_generation_actual_usage_state"),
			("execution", "0242_external_agent_history"),
			("execution", "0243_external_agent_history_state"),
			("execution", "0244_external_agent_sign_in"),
			("execution", "0245_external_agent_sign_in_state"),
			("execution", "0246_model_relations"),
			("execution", "0246_merge_topology_and_actual_usage"),
			("execution", "0247_task_layer_sources"),
			("execution", "0248_task_layer_release"),
			("execution", "0249_task_capacity_waits"),
			("execution", "0250_invocation_unrecorded"),
			("execution", "0251_invocation_unrecorded_state"),
			("execution", "0252_task_layer_unsaved"),
			("execution", "0253_inference_attempt_throttle"),
			("execution", "0254_task_pod_reservation"),
			("execution", "0255_task_capacity_wait_kind"),
			("execution", "0256_subnode_journal"),
			("execution", "0274_execution_cell_keys"),
			("execution", "0275_merge_subnode_journal_and_cells"),
			("execution", "0284_workload_egress_credentials"),
			("execution", "0285_gateway_row_locks"),
			("execution", "0286_merge_collaboration_execution_heads"),
			("execution", "0287_subnode_journal_index_state"),
			("execution", "0288_subnode_journal_primary_key_state"),
			("execution", "0289_journal_and_egress_constraint_state"),
			("execution", "0290_remote_preview_read_locks"),
			("execution", "0291_journal_tenant_roots"),
			("execution", "0292_egress_service_version"),
			("execution", "0293_egress_attachment_deadline"),
			("execution", "0294_task_layer_captures"),
			("execution", "0295_task_layer_captures_state"),
			("execution", "0296_tenant_references"),
			("execution", "0297_task_layer_storage"),
			("execution", "0298_merge_topology_and_model_relations"),
			("execution", "0299_task_layer_preservation_blocked"),
			("execution", "0247_external_agent_exchange_tenant"),
			("execution", "0300_merge_topology_and_external_agent_tenant"),
			("execution", "0301_layer_capture_relation"),
			("execution", "0302_egress_credential_relations"),
			("execution", "0303_provider_usage"),
			("execution", "0304_provider_usage_state"),
			("execution", "0303_context_journals"),
			("execution", "0303_task_pod_base_update"),
			("execution", "0304_context_journals_state"),
			("execution", "0301_task_layer_state_machines"),
			("execution", "0302_task_layer_state_machines_state"),
			("execution", "0303_task_layer_copy_and_fold"),
			("execution", "0304_task_layer_copy_and_fold_state"),
			("execution", "0305_event_publication"),
			("execution", "0306_upload_transfer_leases"),
			("execution", "0307_placement_wait_indexes"),
			("execution", "0308_placement_wait_fence"),
			("execution", "0303_cache_diagnostics"),
			("execution", "0304_cache_retention"),
			("execution", "0309_merge_placement_and_cache"),
			("execution", "0310_ask_delivery"),
			("execution", "0310_merge_placement_and_journals"),
			("execution", "0310_merge_task_pod_base_update"),
			("execution", "0310_run_causes"),
			("execution", "0311_run_leases"),
			("execution", "0312_run_inbox_heads"),
			("execution", "0313_card_heads"),
			("execution", "0314_settle_requests"),
			("execution", "0315_trigger_locks"),
			("execution", "0316_card_effects"),
			("execution", "0317_run_interventions"),
			("execution", "0318_merge_runner_and_card_writer"),
			("execution", "0319_merge_interventions_and_runner"),
			("execution", "0320_merge_ask_delivery"),
			("execution", "0321_merge_context_journals"),
			("execution", "0322_merge_provider_usage"),
			("execution", "0323_task_settlements"),
			("execution", "0324_external_agent_profile_holds"),
			("execution", "0325_external_agent_profile_holds_state"),
			("execution", "0326_settle_wait_state"),
			("execution", "0327_conductor_request_ledgers"),
			("execution", "0328_blob_deletion_fencing"),
			("execution", "0329_checkpoint_trees"),
			("execution", "0330_checkpoint_trees_state"),
			("execution", "0331_activation_wake_schedule"),
			("execution", "0332_card_judge_requests"),
			("execution", "0333_drive_job_staging"),
			("execution", "0334_drive_job_staging_state"),
			("execution", "0335_journal_maintenance"),
			("execution", "0336_cancelled_failure_delivery_backoff"),
			("execution", "0337_pod_heartbeats"),
			("execution", "0338_staging_claims"),
			("execution", "0339_pinned_definition_locks"),
			("identity", "0110_threads"),
			("identity", "0111_thread_member_policy"),
			("identity", "0112_budget_lineage"),
			("identity", "0113_budget_notice_delivery"),
			("identity", "0114_policy_revision_backfill"),
			("identity", "0115_suspension_resume_refusal"),
			("identity", "0118_mcp_client_sign_in"),
			("identity", "0119_model_approval_scope"),
			("identity", "0120_oauth_client_provider"),
			("identity", "0124_site_signins"),
			("identity", "0125_site_signins_rls"),
			("identity", "0126_site_signins_state"),
			("knowledge", "0058_threads"),
			("knowledge", "0059_threads_state"),
			("knowledge", "0060_engine_job_error_detail"),
			("knowledge", "0061_keyless_openai_compatible"),
			("knowledge", "0062_thread_index_fallback"),
			("knowledge", "0063_deletion_marks"),
			("knowledge", "0064_memory_read_source_lifetime"),
			("federation", "0030_threads"),
			("federation", "0031_transaction_parts"),
			("federation", "0032_transaction_parts_state"),
		])
		.await;
	fixture.tenant_root("acme").await;
	let node = aidash_domain::nodes::NodeName::derived("acme").to_string();
	let workspace_id = Uuid::new_v4();
	let scratch_space_id = fixture.scratch_space("acme").await;
	// The history before #1008 still has the Workspace table and its goal.
	let workspace = Query::insert()
		.into_table(Alias::new("workspaces"))
		.columns(
			[
				"id",
				"tenant",
				"node",
				"title",
				"goal",
				"state",
				"revision",
				"scratch_space_id",
				"created_by",
			]
			.map(Alias::new),
		)
		.values_panic::<_, reinhardt::query::Value>([
			workspace_id.into(),
			"acme".into(),
			node.clone().into(),
			"Migration".into(),
			"Preserve creation time".into(),
			json!({}).into(),
			0_i64.into(),
			scratch_space_id.into(),
			"alice".into(),
		])
		.to_string(PostgresQueryBuilder);
	fixture
		.connection
		.execute(&workspace, vec![])
		.await
		.unwrap();
	let run_id = Uuid::new_v4();
	let old_time = chrono::DateTime::parse_from_rfc3339("2020-02-03T04:05:06Z")
		.unwrap()
		.with_timezone(&chrono::Utc);
	let insert = Query::insert()
		.into_table(Alias::new("runs"))
		.columns(
			[
				"id",
				"tenant",
				"task_id",
				"workspace_id",
				"node",
				"home_node",
				"agent_id",
				"agent_version",
				"updated_at",
			]
			.map(Alias::new),
		)
		.values_panic::<_, reinhardt::query::Value>([
			run_id.into(),
			"acme".into(),
			Uuid::new_v4().into(),
			workspace_id.into(),
			node.clone().into(),
			format!("aidash://migration/{node}").into(),
			"agent".into(),
			"1".into(),
			old_time.into(),
		])
		.to_string(PostgresQueryBuilder);
	fixture.connection.execute(&insert, vec![]).await.unwrap();
	fixture.migrate().await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	// The full history renamed the table (#1009).
	let select = Query::select()
		.columns([Alias::new("created_at"), Alias::new("updated_at")])
		.from(Alias::new("task_executions"))
		.and_where(Expr::col(Alias::new("id")).eq(Expr::value(run_id)))
		.to_string(PostgresQueryBuilder);
	let (created, updated): (chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>) =
		sqlx::query_as(&select).fetch_one(&pool).await.unwrap();
	assert_eq!((created, updated), (old_time, old_time));
	let mut update_tx = aidash_server::database::native::Pool::from(pool.clone())
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		&mut *update_tx,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(run_id)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value(
					Alias::new("updated_at"),
					old_time + chrono::Duration::days(1),
				)
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(run_id)));
		},
	)
	.await
	.unwrap();
	update_tx.commit().await.unwrap();
	let (created, updated): (chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>) =
		sqlx::query_as(&select).fetch_one(&pool).await.unwrap();
	assert_eq!(created, old_time);
	assert_eq!(updated, old_time + chrono::Duration::days(1));
}

#[rstest]
#[tokio::test]
async fn nonempty_generation_reads_sql_assets_and_replays_only_logical_state(
	#[future] fresh_database: MigrationFixture,
) {
	// Arrange: change one logical field in a disposable copy of the full history.
	let fixture = fresh_database.await;
	let mut command = deployment_command(&fixture.url, fixture.directory.path());
	let root = fixture.directory.path().join("migrations");
	let history = root.join("workspaces/0007_model_state.rs");
	let original = std::fs::read_to_string(&history).unwrap();
	let model = "name: \"tasks\".to_string(),";
	let (prefix, task_state) = original.split_once(model).unwrap();
	let field = concat!(
		"ColumnDefinition::new(\"description\", FieldType::Text)\n",
		"\t\t\t\t\t.with_not_null(true)",
	);
	assert_eq!(task_state.matches(field).count(), 1);
	let edited = format!(
		"{prefix}{model}{}",
		task_state.replacen(
			field,
			&field.replace(".with_not_null(true)", ".with_not_null(false)"),
			1,
		)
	);
	std::fs::write(&history, &edited).unwrap();
	let before = FilesystemSource::new(&root).all_migrations().await.unwrap();
	assert_eq!(before.len(), history_size().await);
	let predecessor = build_state_from_files(&FilesystemSource::new(&root))
		.await
		.unwrap();
	assert!(predecessor.find_model_by_table("tasks").unwrap().fields["description"].nullable);
	let mut input_files = Vec::new();
	let mut directories = vec![root.clone()];
	while let Some(directory) = directories.pop() {
		for entry in std::fs::read_dir(directory).unwrap() {
			let path = entry.unwrap().path();
			if path.is_dir() {
				directories.push(path);
			} else {
				input_files.push((path.clone(), std::fs::read(path).unwrap()));
			}
		}
	}
	let bin = fixture.directory.path().join("src/bin");
	std::fs::create_dir_all(&bin).unwrap();
	std::fs::copy(
		PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/bin/manage.rs"),
		bin.join("manage.rs"),
	)
	.unwrap();
	command
		.args([
			"makemigrations",
			"workspaces",
			"--state-source",
			"files",
			"--name",
			"task_description_probe",
		])
		.stdin(Stdio::null());

	// Act: save through the native repository against existing include_str! DDL.
	// The first CLI process can start cold and must parse the full migration history.
	let generation_deadline = Duration::from_secs(90);
	let output = tokio::time::timeout(generation_deadline, command.output())
		.await
		.expect("nonempty migration generation must complete")
		.unwrap();

	// Assert: exactly one field repair is generated, with the existing dependency.
	assert!(
		output.status.success(),
		"{}\n{}",
		String::from_utf8_lossy(&output.stdout),
		String::from_utf8_lossy(&output.stderr)
	);
	let after = FilesystemSource::new(&root).all_migrations().await.unwrap();
	assert_eq!(after.len(), before.len() + 1);
	for migration in &before {
		let retained = after
			.iter()
			.find(|item| item.app_label == migration.app_label && item.name == migration.name)
			.unwrap();
		assert_eq!(
			serde_json::to_value(retained).unwrap(),
			serde_json::to_value(migration).unwrap()
		);
	}
	assert_eq!(std::fs::read_to_string(history).unwrap(), edited);
	let generated = after
		.iter()
		.find(|migration| {
			migration.app_label == "workspaces"
				&& migration.name.ends_with("_task_description_probe")
				&& !before.iter().any(|item| {
					item.app_label == migration.app_label && item.name == migration.name
				})
		})
		.unwrap();
	let workspaces_head = single_app_head(&before, "workspaces");
	assert_eq!(
		generated.dependencies,
		vec![("workspaces".to_owned(), workspaces_head)]
	);
	assert_eq!(generated.operations.len(), 1);
	let reinhardt::db::migrations::Operation::AlterColumn {
		table,
		column,
		new_definition,
		..
	} = &generated.operations[0]
	else {
		panic!("the generated migration must repair one column");
	};
	assert_eq!(table, "tasks");
	assert_eq!(column, "description");
	assert!(new_definition.not_null);
	assert_eq!(
		new_definition.type_definition,
		reinhardt::db::migrations::FieldType::Text
	);

	// Replay the same edited history plus the saved repair through the real CLI.
	let mut check = tokio::process::Command::new(env!("CARGO_BIN_EXE_manage"));
	check
		.env_clear()
		.envs(
			command
				.as_std()
				.get_envs()
				.filter_map(|(key, value)| value.map(|value| (key, value))),
		)
		.current_dir(fixture.directory.path())
		.args([
			"makemigrations",
			"--state-source",
			"files",
			"--dry-run",
			"--check",
		])
		.stdin(Stdio::null())
		.kill_on_drop(true);
	let output = tokio::time::timeout(generation_deadline, check.output())
		.await
		.expect("the saved logical repair must replay")
		.unwrap();
	assert!(
		output.status.success(),
		"{}\n{}",
		String::from_utf8_lossy(&output.stdout),
		String::from_utf8_lossy(&output.stderr)
	);
	assert!(String::from_utf8_lossy(&output.stdout).contains("No changes detected"));
	for (path, content) in input_files {
		assert_eq!(std::fs::read(&path).unwrap(), content, "{}", path.display());
	}
	assert!(
		DatabaseMigrationRecorder::new(fixture.connection)
			.get_applied_migrations_if_present()
			.await
			.unwrap()
			.is_empty()
	);
}

impl MigrationFixture {
	async fn migrate(&self) {
		self.migrate_excluding(&[]).await;
	}

	/// The Tenant root record that a Tenant-owned row references.
	async fn tenant_root(&self, name: &str) {
		let insert = Query::insert()
			.into_table(Alias::new("tenants"))
			.columns(["name", "personal", "created_at", "created_by_kind"].map(Alias::new))
			.from_subquery(
				Query::select()
					.expr(Expr::value(name))
					.expr(Expr::value(false))
					.expr(Expr::cust("clock_timestamp()"))
					.expr(Expr::value("deployment_administrator"))
					.to_owned(),
			)
			.on_conflict(
				reinhardt::query::OnConflict::column(Alias::new("name"))
					.do_nothing()
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder);
		self.connection.execute(&insert, vec![]).await.unwrap();
		let node = aidash_domain::nodes::NodeName::derived(name);
		for sql in [
			Query::insert()
				.into_table(Alias::new("node_names"))
				.columns(["name", "tenant", "created_at"].map(Alias::new))
				.from_subquery(
					Query::select()
						.expr(Expr::value(node.as_str()))
						.expr(Expr::value(name))
						.expr(Expr::cust("clock_timestamp()"))
						.to_owned(),
				)
				.on_conflict(
					reinhardt::query::OnConflict::column(Alias::new("name"))
						.do_nothing()
						.to_owned(),
				)
				.to_string(PostgresQueryBuilder),
			Query::insert()
				.into_table(Alias::new("nodes"))
				.columns(
					[
						"tenant",
						"name",
						"label",
						"is_default",
						"created_at",
						"created_by_kind",
					]
					.map(Alias::new),
				)
				.from_subquery(
					Query::select()
						.expr(Expr::value(name))
						.expr(Expr::value(node.as_str()))
						.expr(Expr::value("Default"))
						.expr(Expr::value(true))
						.expr(Expr::cust("clock_timestamp()"))
						.expr(Expr::value("deployment_administrator"))
						.to_owned(),
				)
				.on_conflict(
					reinhardt::query::OnConflict::columns([
						Alias::new("tenant"),
						Alias::new("name"),
					])
					.do_nothing()
					.to_owned(),
				)
				.to_string(PostgresQueryBuilder),
		] {
			self.connection.execute(&sql, vec![]).await.unwrap();
		}
	}

	async fn scratch_space(&self, tenant: &str) -> Uuid {
		let id = Uuid::new_v4();
		let node = aidash_domain::nodes::NodeName::derived(tenant).to_string();
		let insert = Query::insert()
			.into_table(Alias::new("scratch_spaces"))
			.columns(
				[
					"id",
					"tenant",
					"node",
					"name",
					"creator",
					"state",
					"created_at",
					"last_used_at",
				]
				.map(Alias::new),
			)
			.values_panic::<_, reinhardt::query::Value>([
				id.into(),
				tenant.into(),
				node.into(),
				"Fixture".into(),
				"alice".into(),
				"active".into(),
				chrono::Utc::now().into(),
				chrono::Utc::now().into(),
			])
			.to_string(PostgresQueryBuilder);
		self.connection.execute(&insert, vec![]).await.unwrap();
		id
	}

	/// Applies the history as it was before Issue #243's migrations.
	async fn migrate_before_tenant_registry(&self) {
		self.migrate_before_goals(TENANT_REGISTRY_MIGRATIONS).await;
	}

	async fn migrate_before_goals(&self, excluded: &[(&str, &str)]) {
		let excluded = excluded
			.iter()
			.chain(GOAL_MIGRATIONS)
			.copied()
			.collect::<Vec<_>>();
		self.migrate_excluding(&excluded).await;
	}

	async fn migrate_excluding(&self, excluded: &[(&str, &str)]) {
		let omitted = if excluded.is_empty() {
			Vec::new()
		} else {
			// A historical fixture may omit named migrations across apps.
			// Keep every descendant out of the staged history until its parents return.
			let migrations =
				FilesystemSource::new(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"))
					.all_migrations()
					.await
					.unwrap();
			let mut omitted = excluded
				.iter()
				.map(|&(app, name)| (app.to_owned(), name.to_owned()))
				.collect::<BTreeSet<_>>();
			loop {
				let before = omitted.len();
				for migration in &migrations {
					if migration
						.dependencies
						.iter()
						.any(|key| omitted.contains(key))
					{
						omitted.insert((migration.app_label.clone(), migration.name.clone()));
					}
				}
				if omitted.len() == before {
					break;
				}
			}
			omitted.into_iter().collect()
		};
		let excluded = omitted
			.iter()
			.map(|(app, name)| (app.as_str(), name.as_str()))
			.collect::<Vec<_>>();
		let recorder = DatabaseMigrationRecorder::new(self.connection.clone());
		let before = recorder
			.get_applied_migrations_if_present()
			.await
			.unwrap()
			.len();
		let log_path = self.directory.path().join("migrate.log");
		let log = File::create(&log_path).unwrap();
		let mut command = deployment_command_excluding(&self.url, self.directory.path(), &excluded);
		command
			.arg("migrate")
			.stdin(Stdio::null())
			.stdout(log.try_clone().unwrap())
			.stderr(log)
			.kill_on_drop(true);
		// A fresh history can wait for the shared build/test memory lease on busy hosts.
		let result = tokio::time::timeout(Duration::from_secs(600), command.status()).await;
		let output = std::fs::read_to_string(log_path).unwrap();
		assert!(
			result.is_ok(),
			"manage migrate exceeded its deadline: {output}"
		);
		assert!(
			result.unwrap().unwrap().success(),
			"manage migrate failed: {output}"
		);
		let after = recorder
			.get_applied_migrations_if_present()
			.await
			.unwrap()
			.len();
		assert!(
			after >= before,
			"forward migration must preserve applied history"
		);
		assert!(
			output.contains(&format!(
				"Applied {} migration(s) successfully",
				after - before
			)),
			"manage migrate must report newly applied records, including zero on replay: {output}"
		);
	}
}

#[rstest]
#[case::empty_database(false)]
#[case::applied_database(true)]
#[tokio::test]
async fn preserved_baseline_does_not_generate_table_recreation(
	#[future] fresh_database: MigrationFixture,
	#[case] apply_schema: bool,
) {
	// Arrange: the physical baseline and its ORM state share one native ledger.
	let fixture = fresh_database.await;
	if apply_schema {
		fixture.migrate().await;
	}
	let bin = fixture.directory.path().join("src/bin");
	std::fs::create_dir_all(&bin).unwrap();
	std::fs::copy(
		PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/bin/manage.rs"),
		bin.join("manage.rs"),
	)
	.unwrap();
	let mut command = deployment_command(&fixture.url, fixture.directory.path());
	command.args(["makemigrations", "--check", "--dry-run"]);
	let log_path = fixture.directory.path().join("schema-check.log");
	let log = File::create(&log_path).unwrap();
	command.stdout(log.try_clone().unwrap()).stderr(log);
	// Act: use the shipped command, including installed-app model scope.
	let started = std::time::Instant::now();
	let mut child = command.spawn().unwrap();
	eprintln!(
		"schema-check child={} log={}",
		child.id().unwrap(),
		log_path.display()
	);
	let result = tokio::time::timeout(Duration::from_secs(35), child.wait()).await;
	eprintln!("schema-check elapsed={:?}", started.elapsed());
	let output = std::fs::read_to_string(log_path).unwrap();
	assert!(
		result.is_ok(),
		"manage makemigrations exceeded its deadline: {output}"
	);
	// Assert: neither built-in auth tables nor existing Aidash tables are proposed.
	assert!(
		result.unwrap().unwrap().success(),
		"manage makemigrations failed: {output}"
	);
	assert!(output.contains("No changes detected"));
	if apply_schema {
		// A logical checkpoint must retain the live activation lookup in PostgreSQL.
		let pool = fixture.connection.clone().into_postgres().unwrap();
		// Model-only changes must preserve the guards on the physical tables.
		for (table, constraint) in [
			("authorization_decision_counts", "decision_counts_valid"),
			(
				"authorization_decision_counts",
				"decision_counts_increment_key",
			),
			(
				"authorization_decision_counts",
				"decision_counts_tenant_root_fkey",
			),
			("drive_index_inputs", "drive_index_inputs_build_id_fkey"),
			("drive_index_parts", "drive_index_parts_input_id_fkey"),
		] {
			let lookup = Query::select()
				.column("constraint_name")
				.from((
					Alias::new("information_schema"),
					Alias::new("table_constraints"),
				))
				.and_where(Expr::col("table_schema").eq("public"))
				.and_where(Expr::col("table_name").eq(table))
				.and_where(Expr::col("constraint_name").eq(constraint))
				.to_string(PostgresQueryBuilder);
			let found: String = sqlx::query_scalar(&lookup).fetch_one(&pool).await.unwrap();
			assert_eq!(found, constraint);
		}
		let query = Query::select()
			.column(Alias::new("indexdef"))
			.from((Alias::new("pg_catalog"), Alias::new("pg_indexes")))
			.and_where(Expr::col("schemaname").eq("public"))
			.and_where(Expr::col("tablename").eq("run_activations"))
			.and_where(Expr::col("indexname").eq("activation_published"))
			.to_string(PostgresQueryBuilder);
		let index: String = sqlx::query_scalar(&query).fetch_one(&pool).await.unwrap();
		assert!(index.contains("(published_seq, generation)"), "{index}");
		assert!(index.contains("state = 'pending'::text"), "{index}");
		assert!(index.contains("published_at IS NOT NULL"), "{index}");
		for (table, name, column) in [
			(
				"subnode_journal_items",
				"subnode_journal_items_child_task",
				"child_task",
			),
			(
				"subnode_journal_participants",
				"subnode_journal_participants_member_task",
				"member_task",
			),
		] {
			let query = Query::select()
				.column(Alias::new("indexdef"))
				.from((Alias::new("pg_catalog"), Alias::new("pg_indexes")))
				.and_where(Expr::col("schemaname").eq("public"))
				.and_where(Expr::col("tablename").eq(table))
				.and_where(Expr::col("indexname").eq(name))
				.to_string(PostgresQueryBuilder);
			let index: String = sqlx::query_scalar(&query).fetch_one(&pool).await.unwrap();
			assert!(index.contains(&format!("{column} IS NOT NULL")), "{index}");
		}
	}
	let applied = DatabaseMigrationRecorder::new(fixture.connection)
		.get_applied_migrations_if_present()
		.await
		.unwrap();
	let migrations = FilesystemSource::new(fixture.directory.path().join("migrations"))
		.all_migrations()
		.await
		.unwrap();
	assert_eq!(
		applied.len(),
		if apply_schema { migrations.len() } else { 0 }
	);
	assert!(
		migrations
			.iter()
			.filter(|migration| migration.state_only)
			.count() >= 201,
		"retain baseline state-only migrations"
	);
}

#[rstest]
#[tokio::test]
async fn remove_agent_cluster_migrates_registry_drafts_requests_and_generation_templates(
	#[future] fresh_database: MigrationFixture,
) {
	let fixture = fresh_database.await;
	let mut plan = MigrationPlan::new();
	plan.migrations =
		FilesystemSource::new(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"))
			.all_migrations()
			.await
			.unwrap();
	plan.sort().unwrap();
	let baseline = plan
		.migrations
		.iter()
		.filter(|migration| match migration.app_label.as_str() {
			"registry" => migration.name.as_str() < "0054_",
			"execution" => migration.name.as_str() < "0089_",
			// The Thread rename (#1008) follows every app's later history.
			"workspaces" => migration.name.as_str() < "0049_",
			"identity" => migration.name.as_str() < "0110_",
			"knowledge" => migration.name.as_str() < "0058_",
			"federation" => migration.name.as_str() < "0028_",
			_ => true,
		})
		.cloned()
		.collect::<Vec<_>>();
	let mut executor = DatabaseMigrationExecutor::new(fixture.connection.clone());
	executor.apply_migrations(&baseline).await.unwrap();
	fixture.tenant_root("acme").await;
	fixture.tenant_root("beta").await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let mut tx = aidash_server::database::scope::begin_fixture_deployment(&pool)
		.await
		.unwrap();
	sqlx::query("SELECT set_config('aidash.marketplace_writer', '1', true)")
		.execute(&mut *tx)
		.await
		.unwrap();
	// This fixture predates registry/0096, so it must use the key allowlist of
	// that history. registry/0105 rewrites max_output_tokens into the required
	// provider_max_output_tokens before it adds registry_model_output_spec.
	let model = json!({"id":"fixture-model","version":"1.0.0","kind":"model","name":{"en":"Model"},"description":{"en":"Fixture"},"config":{"provider":"openrouter","model_id":"fixture","endpoint":"http://127.0.0.1:1/v1","context_window":32768,"max_output_tokens":4096,"modalities":["text"],"cost":{}}});
	let mut agent = json!({"id":"fixture-agent","version":"1.0.0","kind":"agent","name":{"en":"Agent"},"description":{"en":"Fixture"},"config":{"schema_version":1,"model":{"id":"fixture-model","version":"1.0.0"},"instructions":"Work","bindings":[],"remove_default":[],"cluster":null}});
	for tenant in ["acme", "beta"] {
		for entry in [&model, &agent] {
			sqlx::query(
				"INSERT INTO registry (tenant,id,version,kind,metadata) VALUES ($1,$2,'1.0.0',$3,$4)",
			)
			.bind(tenant)
			.bind(entry["id"].as_str().unwrap())
			.bind(entry["kind"].as_str().unwrap())
			.bind(entry)
			.execute(&mut *tx)
			.await
			.unwrap();
		}
	}
	let cluster = json!({"id":"fixture-team","version":"1.0.0","kind":"cluster","name":{"en":"Team"},"description":{"en":"Fixture"},"config":{"coordinator":{"id":"fixture-agent","version":"1.0.0"}}});
	sqlx::query("INSERT INTO registry (tenant,id,version,kind,metadata) VALUES ('acme','fixture-team','1.0.0','cluster',$1)").bind(&cluster).execute(&mut *tx).await.unwrap();
	agent["config"]["cluster"] = json!({"id":"fixture-team","version":"1.0.0"});
	sqlx::query(
		"UPDATE registry SET metadata=$1 WHERE tenant='acme' AND id='fixture-agent' AND version='1.0.0'",
	)
	.bind(&agent)
	.execute(&mut *tx)
	.await
	.unwrap();
	agent["id"] = json!("mkt-fixture");
	agent["installation"] =
		json!({"contract":1,"tenant":"acme","installation":"fixture","revision":1});
	sqlx::query("INSERT INTO registry (tenant,id,version,kind,metadata) VALUES ('acme','mkt-fixture','1.0.0','agent',$1)").bind(&agent).execute(&mut *tx).await.unwrap();
	sqlx::query("INSERT INTO agent_drafts (id,tenant,owner,managed_id,entry,documents) VALUES ($1,'acme','alice','draft',$2,'[]'::jsonb)").bind(Uuid::new_v4()).bind(&agent).execute(&mut *tx).await.unwrap();
	sqlx::query("INSERT INTO registry_requests (tenant,principal,key,request,entity_id) VALUES ('acme','alice',$1,$2,'fixture-agent')").bind(Uuid::new_v4()).bind(&agent).execute(&mut *tx).await.unwrap();
	let spec = json!({"template":agent});
	sqlx::query(
		"INSERT INTO authorization_bundles (tenant,revision,document) VALUES ('acme',1,'{}'::jsonb)",
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	sqlx::query(
		"INSERT INTO generation_policies (tenant,id,revision,spec) VALUES ('acme','fixture',1,$1)",
	)
	.bind(&spec)
	.execute(&mut *tx)
	.await
	.unwrap();
	sqlx::query("INSERT INTO generation_policy_history (tenant,policy_id,revision,spec,actor) VALUES ('acme','fixture',1,$1,'alice')").bind(&spec).execute(&mut *tx).await.unwrap();
	let credential = Uuid::new_v4();
	sqlx::query("INSERT INTO authorization_credentials (id,tenant,subject,token_hash,expires_at,issued_by) VALUES ($1,'acme','alice',$2,now()+interval '1 hour','fixture')")
		.bind(credential).bind(vec![0_u8; 32]).execute(&mut *tx).await.unwrap();
	let node = aidash_domain::nodes::NodeName::derived("acme");
	sqlx::query("INSERT INTO generation_requests (id,tenant,policy_id,policy_revision,task_id,workspace_id,credential_id,root_subject,subject_chain,agent_id,agent_version,definition,status,reason,depth,token_limit,expires_at,home_node,node,foreign_intent) VALUES ($1,'acme','fixture',1,$2,$3,$4,'alice',ARRAY['alice'],'fixture-agent','1.0.0',$5,'QUEUED','fixture',1,100,now()+interval '1 hour','aidash://remote',$6,'{}'::jsonb)")
		.bind(Uuid::new_v4()).bind(Uuid::new_v4()).bind(Uuid::new_v4()).bind(credential).bind(&spec["template"]).bind(node.as_str()).execute(&mut *tx).await.unwrap();
	tx.commit().await.unwrap();

	executor.apply_migrations(&plan.migrations).await.unwrap();

	let mut tx = aidash_server::database::scope::begin_fixture_deployment(&pool)
		.await
		.unwrap();
	for query in [
		"SELECT count(*) FROM registry WHERE kind='agent' AND metadata->'config' ? 'cluster'",
		"SELECT count(*) FROM agent_drafts WHERE entry->'config' ? 'cluster'",
		"SELECT count(*) FROM registry_requests WHERE request->'config' ? 'cluster'",
		"SELECT count(*) FROM generation_policies WHERE spec#>'{template,config}' ? 'cluster'",
		"SELECT count(*) FROM generation_policy_history WHERE spec#>'{template,config}' ? 'cluster'",
		"SELECT count(*) FROM generation_requests WHERE definition->'config' ? 'cluster'",
	] {
		let remaining: i64 = sqlx::query_scalar(query).fetch_one(&mut *tx).await.unwrap();
		assert_eq!(remaining, 0, "{query}");
	}
	let agent_count: i64 = sqlx::query_scalar("SELECT count(*) FROM registry WHERE kind='agent'")
		.fetch_one(&mut *tx)
		.await
		.unwrap();
	assert_eq!(agent_count, 3);
	let coordinator: String = sqlx::query_scalar("SELECT metadata#>>'{config,coordinator,id}' FROM registry WHERE tenant='acme' AND id='fixture-team'")
		.fetch_one(&mut *tx).await.unwrap();
	assert_eq!(coordinator, "fixture-agent");
	let stored: serde_json::Value =
		sqlx::query_scalar("SELECT metadata FROM registry WHERE id='mkt-fixture'")
			.fetch_one(&mut *tx)
			.await
			.unwrap();
	assert_eq!(stored["installation"]["revision"], 1);
	assert_eq!(stored["config"]["instructions"], "Work");
	let installed: aidash_domain::registry::Entry = serde_json::from_value(stored.clone()).unwrap();
	let _: aidash_domain::registry::bindings::AgentBindings =
		serde_json::from_value(installed.config).unwrap();
	let accepts: bool = sqlx::query_scalar("SELECT public.aidash_agent_bindings_is_valid($1)")
		.bind(&stored["config"])
		.fetch_one(&mut *tx)
		.await
		.unwrap();
	assert!(accepts);
	let mut old = stored["config"].clone();
	old["cluster"] = serde_json::Value::Null;
	let accepts_old: bool = sqlx::query_scalar("SELECT public.aidash_agent_bindings_is_valid($1)")
		.bind(&old)
		.fetch_one(&mut *tx)
		.await
		.unwrap();
	assert!(!accepts_old);
	let guarded = sqlx::query(
		"UPDATE registry SET metadata=metadata WHERE tenant='acme' AND id='mkt-fixture'",
	)
	.execute(&mut *tx)
	.await
	.unwrap_err();
	assert!(
		guarded
			.to_string()
			.contains("unsupported Marketplace writer")
	);
	tx.rollback().await.unwrap();
}

async fn try_insert_direct_thread(
	connection: &BackendConnection,
	thread: &Thread,
) -> aidash_server::Result<()> {
	let pool =
		aidash_server::database::native::Pool::from(connection.clone().into_postgres().unwrap());
	let mut tx = pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await?;
	let result = aidash_server::database::lock_order::execute_fresh_row(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::Threads,
		aidash_server::database::lock_order::LockKey::Uuid(thread.id),
		None,
		|insert| {
			insert
				.columns([
					"id",
					"tenant",
					"node",
					"scratch_space_id",
					"title",
					"created_by",
					"revision",
					"scratch_wipe_requested",
					"conducted",
					"node_readable",
					"card_number",
				])
				.from_subquery(
					Query::select()
						.expr(Expr::value(thread.id))
						.expr(Expr::value(thread.tenant.clone()))
						.expr(Expr::value(thread.node.clone()))
						.expr(Expr::value(thread.scratch_space_id))
						.expr(Expr::value(thread.title.clone()))
						.expr(Expr::value(thread.created_by.clone()))
						.expr(Expr::value(thread.revision))
						.expr(Expr::value(thread.scratch_wipe_requested))
						.expr(Expr::value(thread.conducted))
						.expr(Expr::value(thread.node_readable))
						.expr(Expr::value(thread.card_number))
						.to_owned(),
				);
		},
	)
	.await;
	match result {
		Ok(_) => tx.commit().await,
		Err(error) => {
			let _ = tx.rollback().await;
			Err(error)
		}
	}
}

fn direct_thread(scratch_space_id: Uuid, title: &str) -> Thread {
	Thread::build()
		.scratch_space(scratch_space_id)
		.created_by("alice")
		.id(Uuid::new_v4())
		.tenant("acme")
		.node(aidash_domain::nodes::NodeName::derived("acme").to_string())
		.title(title)
		.revision(0)
		.deleted_at(None)
		.scratch_wipe_requested(false)
		.conducted(false)
		.node_readable(false)
		.card_number(Some(0))
		.card_thread_id(None)
		.closed_at(None)
		.root_failed_at(None)
		.archived_at(None)
		.incoming_admission(None)
		.topology(None)
		.task_plan(None)
		.playbooks(None)
		.reference_snapshots(None)
		.finish()
}

#[rstest]
#[tokio::test]
async fn reply_room_rewrites_existing_model_output_limit_before_its_check(
	#[future] fresh_database: MigrationFixture,
) {
	// Arrange: stop before registry/0106 and seed the pre-#1210 model shape.
	let fixture = fresh_database.await;
	fixture
		.migrate_excluding(&[("registry", "0106_reply_room")])
		.await;
	fixture.tenant_root("acme").await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let mut tx = aidash_server::database::scope::begin_fixture_deployment(&pool)
		.await
		.unwrap();
	for (id, provider_maximum) in [
		("legacy-model", None),
		("catalog-model", Some(json!(8192))),
		("null-maximum", Some(serde_json::Value::Null)),
		("default-limit", None),
	] {
		let mut config = json!({
			"provider": "openai_compatible",
			"model_id": "fixture",
			"endpoint": "http://127.0.0.1:1/v1",
			"context_window": 32768,
			"max_output_tokens": 4096,
			"modalities": ["text"],
			"cost": {},
		});
		if let Some(maximum) = provider_maximum {
			config["provider_max_output_tokens"] = maximum;
		}
		if id == "default-limit" {
			config.as_object_mut().unwrap().remove("max_output_tokens");
		}
		let model = json!({
			"id": id,
			"version": "1.0.0",
			"kind": "model",
			"name": {"en": "Existing model"},
			"description": {"en": "Existing model"},
			"config": config,
		});
		sqlx::query(
			"INSERT INTO registry (tenant,id,version,kind,metadata) VALUES ('acme',$1,'1.0.0','model',$2)",
		)
		.bind(id)
		.bind(&model)
		.execute(&mut *tx)
		.await
		.unwrap();
	}
	tx.commit().await.unwrap();

	// Act: apply registry/0106 over the existing rows.
	fixture.migrate().await;

	// Assert: the old cap became the provider maximum and the new check holds.
	let mut tx = aidash_server::database::scope::begin_fixture_deployment(&pool)
		.await
		.unwrap();
	for (id, expected) in [
		("legacy-model", 4096),
		("catalog-model", 8192),
		("null-maximum", 4096),
		("default-limit", 4096),
	] {
		let config: serde_json::Value = sqlx::query_scalar(
			"SELECT metadata->'config' FROM registry WHERE tenant='acme' AND id=$1",
		)
		.bind(id)
		.fetch_one(&mut *tx)
		.await
		.unwrap();
		assert_eq!(
			config["provider_max_output_tokens"],
			json!(expected),
			"{id}"
		);
		assert!(config.get("max_output_tokens").is_none(), "{id}: {config}");
		assert_eq!(config["context_window"], json!(32768), "{id}");
		assert_eq!(config["modalities"], json!(["text"]), "{id}");
	}
	tx.rollback().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn native_migrations_build_a_fresh_schema_and_preserve_records_on_replay(
	#[future] fresh_database: MigrationFixture,
) {
	// Arrange: the fixture has no legacy tables or applied migration history.
	let fixture = fresh_database.await;
	let source =
		FilesystemSource::new(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"));
	let migrations = source.all_migrations().await.unwrap();
	let recorder = DatabaseMigrationRecorder::new(fixture.connection.clone());
	assert!(
		recorder
			.get_applied_migrations_if_present()
			.await
			.unwrap()
			.is_empty()
	);

	// Act: invoke the actual management binary, then persist through the native ORM.
	fixture.migrate().await;
	let lease = DatabaseConnectionLease::register(fixture.connection.clone()).unwrap();
	let mut connection = lease.handle();
	fixture.tenant_root("acme").await;
	let scratch_space_id = fixture.scratch_space("acme").await;
	let workspace = direct_thread(scratch_space_id, "After native migration");
	try_insert_direct_thread(&fixture.connection, &workspace)
		.await
		.unwrap();
	fixture.migrate().await;

	// Physical extension indexes and forced policies must survive migration replay.
	let pool = fixture.connection.clone().into_postgres().unwrap();
	assert_tenant_policies(
		&pool,
		&[
			"memory_documents",
			"memory_document_versions",
			"memory_document_reads",
			"memory_remote_document_reads",
			"memory_synonyms",
			"memory_amendments",
			"memory_sources",
			"memory_sharing_grants",
			"memory_document_sources",
			"memory_revocation_fences",
			"memory_fact_supersessions",
			"memory_fact_supersession_sources",
			"memory_fact_undo_pins",
			"memory_reconciliation_states",
			"memory_verified_counter_evidence",
		],
	)
	.await;
	let index = Query::select()
		.column(Alias::new("indexdef"))
		.from(Alias::new("pg_indexes"))
		.and_where(Expr::col("schemaname").eq("public"))
		.and_where(Expr::col("tablename").eq("memory_documents"))
		.and_where(Expr::col("indexname").eq("memory_documents_full_text"))
		.to_string(PostgresQueryBuilder);
	let index: String = sqlx::query_scalar(&index).fetch_one(&pool).await.unwrap();
	assert!(index.contains("USING pgroonga (body, title)"), "{index}");

	// Assert: every generated app migration was applied exactly once and data survived.
	let applied = recorder.get_applied_migrations().await.unwrap();
	let expected: BTreeSet<_> = migrations
		.iter()
		.map(|m| (m.app_label.as_str(), m.name.as_str()))
		.collect();
	let actual: BTreeSet<_> = applied
		.iter()
		.map(|m| (m.app.as_str(), m.name.as_str()))
		.collect();
	assert_eq!(actual, expected);
	assert_eq!(applied.len(), migrations.len());
	let loaded = Thread::objects()
		.filter(Thread::field_id().eq(workspace.id))
		.get_with_db(&mut connection)
		.await
		.unwrap();
	assert_eq!(loaded.title, "After native migration");
	assert_eq!(loaded.card_thread_id(), None);
	assert_eq!(loaded.revision, 0);
	assert_eq!(loaded.card_thread_id, None);
}

async fn assert_image_policies(pool: &PgPool) {
	assert_tenant_policies(
		pool,
		&[
			"agent_knowledge_images",
			"semantic_image_ledgers",
			"semantic_image_publications",
		],
	)
	.await;
}

async fn assert_tenant_policies(pool: &PgPool, tables: &[&str]) {
	for &table_name in tables {
		let table = Query::select()
			.columns([
				Alias::new("relrowsecurity"),
				Alias::new("relforcerowsecurity"),
			])
			.from(Alias::new("pg_class"))
			.and_where(Expr::col(Alias::new("relname")).eq(table_name))
			.to_string(PostgresQueryBuilder);
		let flags: (bool, bool) = sqlx::query_as(&table).fetch_one(pool).await.unwrap();
		assert_eq!(flags, (true, true), "{table_name}");
		let policy = Query::select()
			.column(Alias::new("policyname"))
			.from(Alias::new("pg_policies"))
			.and_where(Expr::col(Alias::new("schemaname")).eq("public"))
			.and_where(Expr::col(Alias::new("tablename")).eq(table_name))
			.and_where(Expr::col(Alias::new("policyname")).eq("tenant_isolation"))
			.to_string(PostgresQueryBuilder);
		let name: String = sqlx::query_scalar(&policy).fetch_one(pool).await.unwrap();
		assert_eq!(name, "tenant_isolation");
	}
}

#[rstest]
#[tokio::test]
async fn budget_notice_delivery_preserves_sent_windows_on_upgrade_and_rollback(
	#[future] fresh_database: MigrationFixture,
) {
	let fixture = fresh_database.await;
	let name = "0113_budget_notice_delivery";
	// Keep the dependent identity migrations out of both histories so 0113
	// can be applied and reversed independently.
	let backfill = ("identity", "0114_policy_revision_backfill");
	fixture
		.migrate_before_goals(&[
			("identity", name),
			backfill,
			("identity", "0115_suspension_resume_refusal"),
			("identity", "0118_mcp_client_sign_in"),
			("identity", "0119_model_approval_scope"),
			("identity", "0120_oauth_client_provider"),
			("identity", "0124_site_signins"),
			("identity", "0125_site_signins_rls"),
			("identity", "0126_site_signins_state"),
		])
		.await;
	fixture.tenant_root("notice-upgrade").await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let id = Uuid::new_v4();
	let sent_at = chrono::DateTime::from_timestamp(1_790_000_000, 0).unwrap();
	let insert = Query::insert()
		.into_table(Alias::new("budgets"))
		.columns(
			[
				"id",
				"tenant",
				"scope_kind",
				"scope_key",
				"period",
				"soft_limit_nanocredits",
				"on_hard_limit",
				"recipients",
				"revision",
				"created_at",
				"created_by",
				"updated_at",
			]
			.map(Alias::new),
		)
		.from_subquery(
			Query::select()
				.expr(Expr::value(id))
				.expr(Expr::value("notice-upgrade"))
				.expr(Expr::value("tenant"))
				.expr(Expr::value(""))
				.expr(Expr::value("monthly"))
				.expr(Expr::value(10_i64))
				.expr(Expr::value("stop"))
				.expr(Expr::cust("ARRAY['ops@example.test']"))
				.expr(Expr::value(1_i64))
				.expr(Expr::value(sent_at))
				.expr(Expr::value("alice"))
				.expr(Expr::value(sent_at))
				.to_owned(),
		)
		.to_string(PostgresQueryBuilder);
	sqlx::query(&insert).execute(&pool).await.unwrap();
	let old = Query::insert()
		.into_table(Alias::new("budget_notices"))
		.columns(["budget_id", "tenant", "window_start", "sent_at"].map(Alias::new))
		.values_panic([
			Expr::value(id),
			Expr::value("notice-upgrade"),
			Expr::value(sent_at),
			Expr::value(sent_at),
		])
		.to_string(PostgresQueryBuilder);
	sqlx::query(&old).execute(&pool).await.unwrap();
	let notices = Query::select()
		.column(Alias::new("sent_at"))
		.from(Alias::new("budget_notices"))
		.and_where(Expr::col("budget_id").eq(Expr::value(id)))
		.order_by(Alias::new("window_start"), reinhardt::query::Order::Asc)
		.to_string(PostgresQueryBuilder);
	let read_notices = async || -> Vec<Option<chrono::DateTime<chrono::Utc>>> {
		sqlx::query_scalar(&notices).fetch_all(&pool).await.unwrap()
	};

	fixture
		.migrate_before_goals(&[backfill, ("identity", "0115_suspension_resume_refusal")])
		.await;
	assert_eq!(read_notices().await, vec![Some(sent_at)]);
	let pending = Query::insert()
		.into_table(Alias::new("budget_notices"))
		.columns(["budget_id", "tenant", "window_start", "spent_nanocredits"].map(Alias::new))
		.values_panic([
			Expr::value(id),
			Expr::value("notice-upgrade"),
			Expr::value(sent_at + chrono::Duration::days(31)),
			Expr::value(12_i64),
		])
		.to_string(PostgresQueryBuilder);
	sqlx::query(&pending).execute(&pool).await.unwrap();
	assert_eq!(read_notices().await, vec![Some(sent_at), None]);

	let source =
		FilesystemSource::new(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"));
	let migration = source.get_migration("identity", name).await.unwrap();
	let mut executor = DatabaseMigrationExecutor::new(fixture.connection.clone());
	executor.rollback_migrations(&[migration]).await.unwrap();
	assert_eq!(read_notices().await, vec![Some(sent_at)]);
}

#[rstest]
#[tokio::test]
async fn image_policy_migrations_reverse_safely(#[future] fresh_database: MigrationFixture) {
	// Arrange: the actual migration graph installs all three policies.
	let fixture = fresh_database.await;
	fixture.migrate().await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	assert_image_policies(&pool).await;
	let source =
		FilesystemSource::new(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"));
	let mut executor =
		reinhardt::db::migrations::DatabaseMigrationExecutor::new(fixture.connection.clone());
	// The retirement dropped tables that the reversals below read (#1981).
	for name in [
		"0091_drive_index_relations",
		"0090_repair_retired_memory_provenance",
		"0089_retire_legacy_hindsight_state",
		"0088_retire_legacy_hindsight",
		"0057_journal_proofs_without_research_state",
		"0056_journal_proofs_without_research",
	] {
		let migration = source.get_migration("knowledge", name).await.unwrap();
		executor.rollback_migrations(&[migration]).await.unwrap();
	}
	let attachment_images = source
		.get_migration("knowledge", "0055_attachment_images")
		.await
		.unwrap();
	executor
		.rollback_migrations(&[attachment_images])
		.await
		.unwrap();
	let state = source
		.get_migration("knowledge", "0054_memory_constraint_state")
		.await
		.unwrap();
	executor.rollback_migrations(&[state]).await.unwrap();
	let proof = source
		.get_migration("knowledge", "0053_memory_journal_proofs")
		.await
		.unwrap();
	executor.rollback_migrations(&[proof]).await.unwrap();
	let scope = source
		.get_migration("knowledge", "0052_memory_sharing_scope")
		.await
		.unwrap();
	executor.rollback_migrations(&[scope]).await.unwrap();
	let memory = source
		.get_migration("knowledge", "0051_recorded_memory")
		.await
		.unwrap();
	executor.rollback_migrations(&[memory]).await.unwrap();
	// Act: undo the knowledge template migration through the real executor.
	let migration = source
		.get_migration("knowledge", "0050_recovery_lifetime_merge")
		.await
		.unwrap();
	executor.rollback_migrations(&[migration]).await.unwrap();
	// The earlier knowledge policies are restored and the registry policy remains.
	assert_image_policies(&pool).await;

	// Undo the registry model state and its table-creating migration in order.
	for name in ["0059_reference_image_byte_state", "0058_reference_images"] {
		let migration = source.get_migration("registry", name).await.unwrap();
		executor.rollback_migrations(&[migration]).await.unwrap();
	}
	let table: Option<String> =
		sqlx::query_scalar("SELECT to_regclass('public.agent_knowledge_images')::text")
			.fetch_one(&pool)
			.await
			.unwrap();
	assert!(table.is_none());
}

#[rstest]
#[tokio::test]
async fn reference_embedding_usage_blocks_rollback_until_usage_is_removed(
	#[future] fresh_database: MigrationFixture,
) {
	let fixture = fresh_database.await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	sqlx::query("CREATE TABLE generation_embedding_usage (purpose text NOT NULL CONSTRAINT generation_embedding_usage_purpose_check CHECK (purpose IN ('query', 'index')))")
		.execute(&pool).await.unwrap();
	let migration =
		FilesystemSource::new(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"))
			.all_migrations()
			.await
			.unwrap()
			.into_iter()
			.find(|migration| {
				migration.app_label == "execution"
					&& migration.name == "0092_reference_embedding_usage"
			})
			.unwrap();
	let mut executor =
		reinhardt::db::migrations::DatabaseMigrationExecutor::new(fixture.connection.clone());
	executor
		.apply_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap();
	sqlx::query("INSERT INTO generation_embedding_usage (purpose) VALUES ('reference')")
		.execute(&pool)
		.await
		.unwrap();
	let error = executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap_err();
	assert!(
		error
			.to_string()
			.contains("reference embedding usage exists"),
		"{error}"
	);
	let retained: i64 = sqlx::query_scalar(
		"SELECT count(*) FROM generation_embedding_usage WHERE purpose = 'reference'",
	)
	.fetch_one(&pool)
	.await
	.unwrap();
	assert_eq!(retained, 1);
	sqlx::query("DELETE FROM generation_embedding_usage")
		.execute(&pool)
		.await
		.unwrap();
	executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap();
}

fn migration_context(url: &str) -> reinhardt::commands::CommandContext {
	let mut context = reinhardt::commands::CommandContext::default();
	context.set_option("database".into(), url.to_owned());
	context.set_option(
		"migrations-dir".into(),
		PathBuf::from(env!("CARGO_MANIFEST_DIR"))
			.join("migrations")
			.to_string_lossy()
			.into_owned(),
	);
	context
}

#[rstest]
#[tokio::test]
async fn preprovisioned_extension_allows_database_scoped_migrations(
	#[future] fresh_database: MigrationFixture,
) {
	// Arrange: the administrator owns the extension, while the application can
	// create objects only in its database and has no superuser privileges.
	let fixture = fresh_database.await;
	let admin = PgPool::connect(&fixture.url).await.unwrap();
	let role = "scoped_fixture";
	sqlx::raw_sql("CREATE EXTENSION pg_jsonschema WITH SCHEMA public; CREATE EXTENSION vector; CREATE EXTENSION pgroonga;")
		.execute(&admin)
		.await
		.unwrap();
	// Role administration has no application-schema builder; fixture ownership
	// and its database are bounded by the Testcontainers guard, including panic.
	sqlx::query(&format!("CREATE ROLE {role} LOGIN"))
		.execute(&admin)
		.await
		.unwrap();
	sqlx::query(&format!("GRANT CREATE ON SCHEMA public TO {role}"))
		.execute(&admin)
		.await
		.unwrap();
	let url = postgres::with_login(&fixture.url, role);
	let context = migration_context(url.as_str());
	// Act: run the exact native bootstrap twice under the scoped role.
	aidash_server::bootstrap::migrations::run(&context)
		.await
		.unwrap();
	aidash_server::bootstrap::migrations::run(&context)
		.await
		.unwrap();
	// Assert: replay retains one ledger and the application owns its tables.
	let count: i64 = sqlx::query_scalar("SELECT count(*) FROM reinhardt_migrations")
		.fetch_one(&admin)
		.await
		.unwrap();
	assert_eq!(count, history_size().await as i64);
	let owner: String = sqlx::query_scalar(
		"SELECT tableowner FROM pg_tables WHERE schemaname='public' AND tablename='threads'",
	)
	.fetch_one(&admin)
	.await
	.unwrap();
	assert_eq!(owner, role);
	let superuser: bool = sqlx::query_scalar("SELECT rolsuper FROM pg_roles WHERE rolname=$1")
		.bind(role)
		.fetch_one(&admin)
		.await
		.unwrap();
	assert!(!superuser);
	// Act: the same restricted role can reverse its own graph, then replay it.
	let mut command = deployment_command(url.as_str(), fixture.directory.path());
	command.args(["migrate", "operations", "zero"]);
	let output = tokio::time::timeout(REVERSE_TO_ZERO, command.output())
		.await
		.unwrap()
		.unwrap();
	// Assert: an administrator's extension survives without ownership transfer.
	assert!(
		output.status.success(),
		"{}\n{}",
		String::from_utf8_lossy(&output.stdout),
		String::from_utf8_lossy(&output.stderr)
	);
	assert!(recorded_keys(&fixture.connection).await.is_empty());
	let extension_owner: String = sqlx::query_scalar(
		"SELECT pg_get_userbyid(extowner) FROM pg_extension WHERE extname='pg_jsonschema'",
	)
	.fetch_one(&admin)
	.await
	.unwrap();
	assert_eq!(extension_owner, "aidash");
	aidash_server::bootstrap::migrations::run(&context)
		.await
		.unwrap();
	assert_eq!(
		recorded_keys(&fixture.connection).await.len(),
		history_size().await
	);
}

#[rstest]
#[tokio::test]
async fn concurrent_startups_serialize_the_complete_native_baseline(
	#[future] fresh_database: MigrationFixture,
) {
	// Arrange: two node startups share a genuinely empty database.
	let fixture = fresh_database.await;
	let context = migration_context(&fixture.url);
	// Act: the application lock includes native ledger creation and every app.
	let (first, second) = tokio::join!(
		aidash_server::bootstrap::migrations::run(&context),
		aidash_server::bootstrap::migrations::run(&context),
	);
	first.unwrap();
	second.unwrap();
	// Assert: no duplicate migration, half-created table, or ledger adoption.
	let applied = DatabaseMigrationRecorder::new(fixture.connection.clone())
		.get_applied_migrations()
		.await
		.unwrap();
	let expected =
		FilesystemSource::new(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"))
			.all_migrations()
			.await
			.unwrap()
			.len();
	assert_eq!(applied.len(), expected);
	assert_eq!(
		applied
			.iter()
			.map(|row| (&row.app, &row.name))
			.collect::<BTreeSet<_>>()
			.len(),
		expected
	);
}

#[rstest]
#[case::unknown("unrelated", "0001_initial", "unknown migration history")]
#[case::missing_dependency("identity", "0002_tables", "inconsistent migration history")]
#[tokio::test]
async fn unknown_or_inconsistent_native_history_is_not_adopted(
	#[future] fresh_database: MigrationFixture,
	#[case] app: &str,
	#[case] migration: &str,
	#[case] message: &str,
) {
	// Arrange: preserve the invalid row as evidence; repair is a manual action.
	let fixture = fresh_database.await;
	let recorder = DatabaseMigrationRecorder::new(fixture.connection.clone());
	recorder.ensure_schema_table().await.unwrap();
	recorder.record_applied(app, migration).await.unwrap();
	// Act
	let error = aidash_server::bootstrap::migrations::run(&migration_context(&fixture.url))
		.await
		.unwrap_err();
	// Assert
	assert!(
		matches!(error, aidash_server::Error::Invalid(ref text) if text.contains(message)),
		"{error}"
	);
	let applied = recorder.get_applied_migrations().await.unwrap();
	assert_eq!(applied.len(), 1);
	assert_eq!(applied[0].app, app);
	assert_eq!(applied[0].name, migration);
}

async fn recorded_keys(connection: &BackendConnection) -> BTreeSet<(String, String)> {
	DatabaseMigrationRecorder::new(connection.clone())
		.get_applied_migrations()
		.await
		.unwrap()
		.into_iter()
		.map(|record| (record.app, record.name))
		.collect()
}

#[rstest]
#[tokio::test]
async fn baseline_preserves_a_preinstalled_extension_during_reversal(
	#[future] fresh_database: MigrationFixture,
) {
	// Arrange: extension ownership belongs to whoever runs the Deployment, before native history.
	let fixture = fresh_database.await;
	let create = reinhardt::db::migrations::Operation::CreateExtension {
		name: "pg_jsonschema".into(),
		if_not_exists: false,
		schema: Some("public".into()),
	}
	.try_to_sql(&SqlDialect::Postgres)
	.unwrap();
	fixture.connection.execute(&create, vec![]).await.unwrap();

	// Act: applying and reversing the graph must leave borrowed infrastructure.
	aidash_server::bootstrap::migrations::run(&migration_context(&fixture.url))
		.await
		.unwrap();
	assert_eq!(
		recorded_keys(&fixture.connection).await.len(),
		history_size().await
	);
	let mut command = deployment_command(&fixture.url, fixture.directory.path());
	command.args(["migrate", "operations", "zero"]);
	let output = tokio::time::timeout(REVERSE_TO_ZERO, command.output())
		.await
		.unwrap()
		.unwrap();

	// Assert: the native graph reverses without assuming extension ownership.
	assert!(
		output.status.success(),
		"{}\n{}",
		String::from_utf8_lossy(&output.stdout),
		String::from_utf8_lossy(&output.stderr)
	);
	assert!(recorded_keys(&fixture.connection).await.is_empty());
	let extensions = fixture
		.connection
		.fetch_all(
			&Query::select()
				.column(Alias::new("extname"))
				.from((Alias::new("pg_catalog"), Alias::new("pg_extension")))
				.and_where(Expr::col(Alias::new("extname")).eq("pg_jsonschema"))
				.to_string(PostgresQueryBuilder),
			vec![],
		)
		.await
		.unwrap();
	assert_eq!(extensions.len(), 1);
	assert_eq!(
		extensions[0].get::<String>("extname").unwrap(),
		"pg_jsonschema"
	);
}

#[rstest]
#[tokio::test]
async fn local_database_preparation_uses_and_replays_the_native_history(
	#[future] fresh_database: MigrationFixture,
) {
	// Arrange: use the copied deployment layout, as the packaged binary does.
	let fixture = fresh_database.await;
	let layout = deployment_command(&fixture.url, fixture.directory.path());
	let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_local-dev-db"));
	command
		.env_clear()
		.envs(
			layout
				.as_std()
				.get_envs()
				.filter_map(|(key, value)| value.map(|value| (key, value))),
		)
		.args([&fixture.url, &fixture.url])
		.kill_on_drop(true);

	// Apply the full graph and replay it in one process. The deadline catches
	// a hung preparation while allowing both passes on a shared CI host.
	let output = tokio::time::timeout(Duration::from_secs(120), command.output())
		.await
		.expect("local database preparation did not complete")
		.unwrap();

	// Assert: local setup runs the shared migrator and its extension version check.
	assert!(
		output.status.success(),
		"{}\n{}",
		String::from_utf8_lossy(&output.stdout),
		String::from_utf8_lossy(&output.stderr)
	);
	let stdout = String::from_utf8_lossy(&output.stdout);
	assert!(stdout.contains("Prepared local Aidash database 1."));
	assert!(stdout.contains("Prepared local Aidash database 2."));
	assert_eq!(
		recorded_keys(&fixture.connection).await.len(),
		history_size().await
	);
}

#[rstest]
#[case::zero("zero")]
#[case::earlier("0002_tables")]
#[case::snapshot("0006_triggers")]
#[tokio::test]
async fn management_refuses_fake_baseline_rollback_without_changing_data_or_history(
	#[future] fresh_database: MigrationFixture,
	#[case] target: &str,
) {
	// Arrange: the baseline has live data and all model-state snapshots recorded.
	let fixture = fresh_database.await;
	fixture.migrate().await;
	let lease = DatabaseConnectionLease::register(fixture.connection.clone()).unwrap();
	fixture.tenant_root("acme").await;
	let scratch_space_id = fixture.scratch_space("acme").await;
	let workspace = direct_thread(scratch_space_id, "Retained");
	try_insert_direct_thread(&fixture.connection, &workspace)
		.await
		.unwrap();
	let before = recorded_keys(&fixture.connection).await;
	let mut command = deployment_command(&fixture.url, fixture.directory.path());
	command.args(["migrate", "marketplace", target, "--fake"]);
	// Act: use the actual management entry point, including the entire preflight.
	let output = tokio::time::timeout(Duration::from_secs(35), command.output())
		.await
		.unwrap()
		.unwrap();
	// Assert: no state snapshot or physical migration is unrecorded.
	assert!(!output.status.success());
	assert!(
		String::from_utf8_lossy(&output.stderr).contains("baseline reversal cannot be faked"),
		"{}",
		String::from_utf8_lossy(&output.stderr)
	);
	assert_eq!(recorded_keys(&fixture.connection).await, before);
	let retained = Thread::objects()
		.filter(Thread::field_id().eq(workspace.id))
		.get_with_db(&mut lease.handle())
		.await
		.unwrap();
	assert_eq!(retained.title, "Retained");
	assert_eq!(retained.revision, 0);
}

#[rstest]
#[tokio::test]
async fn embedding_downgrade_cannot_remove_unresolved_dispatches(
	#[future] fresh_database: MigrationFixture,
) {
	use aidash_server::apps::knowledge::models::EmbeddingAttempt;

	let fixture = fresh_database.await;
	fixture.migrate().await;
	fixture.tenant_root("acme").await;
	let migration =
		FilesystemSource::new(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"))
			.get_migration("knowledge", "0075_embedding_attempts")
			.await
			.unwrap();
	let id = Uuid::new_v4();
	let insert = Query::insert()
		.into_table(Alias::new("embedding_attempts"))
		.columns(
			[
				"id",
				"tenant",
				"build",
				"portion",
				"source",
				"source_id",
				"source_revision",
				"digest",
				"ordinal",
				"target",
				"origin",
				"head",
				"state",
				"started_at",
			]
			.map(Alias::new),
		)
		.from_subquery(
			Query::select()
				.expr(Expr::value(id))
				.expr(Expr::value("acme"))
				.expr(Expr::value("switch/4"))
				.expr(Expr::value("portion"))
				.expr(Expr::value("drive"))
				.expr(Expr::value(Uuid::new_v4()))
				.expr(Expr::value(1_i64))
				.expr(Expr::value("digest"))
				.expr(Expr::value(0_i64))
				.expr(Expr::value("fixture@1.0.0"))
				.expr(Expr::value(id))
				.expr(Expr::value(true))
				.expr(Expr::value("uncertain"))
				.expr(Expr::cust("clock_timestamp()"))
				.to_owned(),
		)
		.to_string(PostgresQueryBuilder);
	fixture.connection.execute(&insert, vec![]).await.unwrap();
	let before = recorded_keys(&fixture.connection).await;
	let lease = DatabaseConnectionLease::register(fixture.connection.clone()).unwrap();
	// A decision settles permission to send again. It cannot establish the
	// result of an earlier physical dispatch, even when the person declined.
	for state in ["uncertain", "sending", "approved", "declined"] {
		let transition = Query::update()
			.table(Alias::new("embedding_attempts"))
			.value_expr(Alias::new("state"), Expr::value(state))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder);
		fixture
			.connection
			.execute(&transition, vec![])
			.await
			.unwrap();
		let mut executor = DatabaseMigrationExecutor::new(fixture.connection.clone());
		let error = executor
			.rollback_migrations(std::slice::from_ref(&migration))
			.await
			.unwrap_err();
		assert!(
			error
				.to_string()
				.contains("embedding_no_unresolved_downgrade"),
			"{state}: {error}"
		);
		assert_eq!(recorded_keys(&fixture.connection).await, before);
		// Read the original physical row through the model used for paid sends.
		let retained = EmbeddingAttempt::objects()
			.filter(EmbeddingAttempt::field_id().eq(id))
			.get_with_db(&mut lease.handle())
			.await
			.unwrap();
		assert_eq!(retained.state, state);
		assert_eq!(
			serde_json::to_value(&retained).unwrap()["build"],
			"switch/4"
		);
	}
}

#[rstest]
#[tokio::test]
async fn out_of_order_physical_reversal_keeps_the_native_ledger(
	#[future] fresh_database: MigrationFixture,
) {
	// Arrange
	let fixture = fresh_database.await;
	fixture.migrate().await;
	let before = recorded_keys(&fixture.connection).await;
	let migrations =
		FilesystemSource::new(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"))
			.all_migrations()
			.await
			.unwrap();
	let migration = migrations
		.into_iter()
		.find(|migration| migration.app_label == "registry" && migration.name == "0002_tables")
		.unwrap();
	let mut executor =
		reinhardt::db::migrations::DatabaseMigrationExecutor::new(fixture.connection.clone());
	// Act
	let error = executor
		.rollback_migrations(&[migration])
		.await
		.unwrap_err();
	// Assert: PostgreSQL refuses dropping a referenced table and atomic rollback
	// retains its ledger entry. The management graph must order dependents first.
	assert!(error.to_string().contains("depend"), "{error}");
	assert_eq!(recorded_keys(&fixture.connection).await, before);
}

#[rstest]
#[tokio::test]
async fn upload_downgrade_preserves_expired_transfers_until_reclamation(
	#[future] fresh_database: MigrationFixture,
) {
	let fixture = fresh_database.await;
	fixture.migrate().await;
	fixture.tenant_root("acme").await;
	let migration =
		FilesystemSource::new(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"))
			.get_migration("execution", "0306_upload_transfer_leases")
			.await
			.unwrap();
	let id = Uuid::new_v4();
	let upload = Uuid::new_v4();
	let insert = Query::insert()
		.into_table(Alias::new("core_blob_uploads"))
		.columns(
			[
				"id",
				"tenant",
				"size",
				"tus_id",
				"assembling",
				"lease_until",
				"purpose",
			]
			.map(Alias::new),
		)
		.values_panic([
			Expr::value(id),
			Expr::value("acme"),
			Expr::value(3_i64),
			Expr::value(upload),
			Expr::value(true),
			Expr::value(chrono::Utc::now() - chrono::Duration::seconds(2)),
			Expr::value("tus"),
		])
		.to_string(PostgresQueryBuilder);
	fixture.connection.execute(&insert, vec![]).await.unwrap();
	let before = recorded_keys(&fixture.connection).await;

	let mut executor = DatabaseMigrationExecutor::new(fixture.connection.clone());
	let error = executor
		.rollback_migrations(&[migration])
		.await
		.unwrap_err();

	assert!(
		error.to_string().contains("upload_transfers_require_drain"),
		"{error}"
	);
	assert_eq!(recorded_keys(&fixture.connection).await, before);
	let stored = Query::select()
		.column(Alias::new("tus_id"))
		.from(Alias::new("core_blob_uploads"))
		.and_where(Expr::col("id").eq(Expr::value(id)))
		.to_string(PostgresQueryBuilder);
	let rows = fixture.connection.fetch_all(&stored, vec![]).await.unwrap();
	assert_eq!(rows[0].get::<Uuid>("tus_id").unwrap(), upload);
}

/// ADR 0255: 0328 makes staging reservations name their purpose, owner,
/// lease and generation, records catalogued generations and keeps deleting
/// markers. Reversal refuses undrained state (an older binary reads no
/// generation keys and knows no markers) and otherwise round-trips, backfilling
/// the purpose of reservations written meanwhile.
#[rstest]
#[tokio::test]
async fn blob_deletion_fencing_round_trips_and_refuses_an_undrained_downgrade(
	#[future] fresh_database: MigrationFixture,
) {
	// Arrange
	let fixture = fresh_database.await;
	fixture.migrate().await;
	fixture.tenant_root("acme").await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let migration =
		FilesystemSource::new(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"))
			.get_migration("execution", "0328_blob_deletion_fencing")
			.await
			.unwrap();
	let digest = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
	let insert_upload = |purpose: Option<&'static str>, generation: Option<i64>, owner: bool| {
		let pool = pool.clone();
		async move {
			sqlx::query(
				"INSERT INTO core_blob_uploads \
				 (id, tenant, size, digest, purpose, owner_id, storage_generation, lease_until) \
				 VALUES ($1, 'acme', 3, $2, $3, $4, $5, clock_timestamp() + interval '1 hour')",
			)
			.bind(Uuid::new_v4())
			.bind(digest)
			.bind(purpose)
			.bind(owner.then(Uuid::new_v4))
			.bind(generation)
			.execute(&pool)
			.await
		}
	};

	// Act + Assert: the constraints refuse malformed reservations.
	let missing_generation = insert_upload(Some("snapshot"), None, true)
		.await
		.unwrap_err();
	assert!(
		missing_generation
			.to_string()
			.contains("core_blob_uploads_staging"),
		"{missing_generation}"
	);
	let missing_owner = insert_upload(Some("fold"), Some(4), false)
		.await
		.unwrap_err();
	assert!(
		missing_owner
			.to_string()
			.contains("core_blob_uploads_staging"),
		"{missing_owner}"
	);
	let owned_object = insert_upload(Some("object"), Some(4), true)
		.await
		.unwrap_err();
	assert!(
		owned_object
			.to_string()
			.contains("core_blob_uploads_staging"),
		"{owned_object}"
	);
	let unbound = sqlx::query(
		"INSERT INTO core_blob_uploads (id, tenant, size, purpose, storage_generation) \
		 VALUES (gen_random_uuid(), 'acme', 3, 'object', 4)",
	)
	.execute(&pool)
	.await
	.unwrap_err();
	assert!(
		unbound.to_string().contains("core_blob_uploads_staging"),
		"a generation comes with its digest: {unbound}"
	);
	let tus_without_transfer = insert_upload(Some("tus"), Some(4), false)
		.await
		.unwrap_err();
	assert!(
		tus_without_transfer
			.to_string()
			.contains("core_blob_uploads_tus_purpose"),
		"{tus_without_transfer}"
	);
	let unknown = insert_upload(Some("other"), Some(4), true)
		.await
		.unwrap_err();
	assert!(
		unknown.to_string().contains("core_blob_uploads_purpose"),
		"{unknown}"
	);
	let unnamed = insert_upload(None, None, false).await.unwrap_err();
	assert!(unnamed.to_string().contains("purpose"), "{unnamed}");

	// A live reservation bound to a generation, a deleting marker and a
	// generation-keyed catalogue row each refuse the downgrade without
	// changing anything.
	let undrained = [
		(
			"INSERT INTO core_blob_uploads (id, tenant, size, digest, purpose, storage_generation) \
			 VALUES (gen_random_uuid(), 'acme', 3, $1, 'object', 7)",
			"DELETE FROM core_blob_uploads WHERE tenant = 'acme' AND digest = $1",
			"blob_staging_requires_drain",
		),
		(
			"INSERT INTO core_blob_uploads \
			 (id, tenant, size, digest, purpose, owner_id, storage_generation, lease_until) \
			 VALUES (gen_random_uuid(), 'acme', 3, $1, 'snapshot', gen_random_uuid(), 7, \
			 clock_timestamp() + interval '1 hour')",
			"DELETE FROM core_blob_uploads WHERE tenant = 'acme' AND digest = $1",
			"blob_staging_requires_drain",
		),
		(
			"INSERT INTO core_blob_deletions \
			 (tenant, digest, deletion_generation, storage_generation, size, catalogued) \
			 VALUES ('acme', $1, 9, 7, 3, false)",
			"DELETE FROM core_blob_deletions WHERE tenant = 'acme' AND digest = $1",
			"blob_deletions_require_drain",
		),
		(
			"INSERT INTO core_blobs (tenant, digest, size, storage_generation) VALUES ('acme', $1, 3, 7)",
			"DELETE FROM core_blobs WHERE tenant = 'acme' AND digest = $1",
			"blob_generations_require_drain",
		),
	];
	let mut executor = DatabaseMigrationExecutor::new(fixture.connection.clone());
	for (insert, delete, guard) in undrained {
		sqlx::query(insert)
			.bind(digest)
			.execute(&pool)
			.await
			.unwrap();
		let before = recorded_keys(&fixture.connection).await;
		let error = executor
			.rollback_migrations(std::slice::from_ref(&migration))
			.await
			.unwrap_err();
		assert!(error.to_string().contains(guard), "{guard}: {error}");
		assert_eq!(recorded_keys(&fixture.connection).await, before);
		sqlx::query(delete)
			.bind(digest)
			.execute(&pool)
			.await
			.unwrap();
	}

	// Drained, the migration reverses: the columns and the table go.
	executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap();
	let present = |table: &'static str, column: &'static str| {
		let pool = pool.clone();
		async move {
			sqlx::query_scalar::<_, bool>(
				"SELECT EXISTS (SELECT 1 FROM information_schema.columns \
				 WHERE table_schema = 'public' AND table_name = $1 AND column_name = $2)",
			)
			.bind(table)
			.bind(column)
			.fetch_one(&pool)
			.await
			.unwrap()
		}
	};
	for (table, column) in [
		("core_blob_uploads", "purpose"),
		("core_blob_uploads", "owner_id"),
		("core_blob_uploads", "storage_generation"),
		("core_blobs", "storage_generation"),
		("core_blob_deletions", "deletion_generation"),
	] {
		assert!(!present(table, column).await, "{table}.{column}");
	}
	// Reservations an older binary writes meanwhile get their purpose back.
	let (object, tus) = (Uuid::new_v4(), Uuid::new_v4());
	sqlx::query("INSERT INTO core_blob_uploads (id, tenant, size) VALUES ($1, 'acme', 3)")
		.bind(object)
		.execute(&pool)
		.await
		.unwrap();
	sqlx::query(
		"INSERT INTO core_blob_uploads (id, tenant, size, tus_id, assembling, lease_until) \
		 VALUES ($1, 'acme', 3, $2, false, clock_timestamp() + interval '2 minutes')",
	)
	.bind(tus)
	.bind(Uuid::new_v4())
	.execute(&pool)
	.await
	.unwrap();
	// A blob an earlier build stored has no generation, and no build reads its
	// key any more: the upgrade refuses it instead of losing it.
	sqlx::query("INSERT INTO core_blobs (tenant, digest, size) VALUES ('acme', $1, 3)")
		.bind(digest)
		.execute(&pool)
		.await
		.unwrap();
	let before = recorded_keys(&fixture.connection).await;
	let unsupported = executor
		.apply_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap_err();
	assert!(
		unsupported.to_string().contains("storage_generation"),
		"{unsupported}"
	);
	assert_eq!(recorded_keys(&fixture.connection).await, before);
	sqlx::query("DELETE FROM core_blobs WHERE tenant = 'acme' AND digest = $1")
		.bind(digest)
		.execute(&pool)
		.await
		.unwrap();
	executor.apply_migrations(&[migration]).await.unwrap();
	let purposes: Vec<(Uuid, String)> = sqlx::query_as(
		"SELECT id, purpose FROM core_blob_uploads WHERE tenant = 'acme' ORDER BY purpose",
	)
	.fetch_all(&pool)
	.await
	.unwrap();
	assert_eq!(
		purposes,
		vec![(object, "object".to_owned()), (tus, "tus".to_owned())]
	);
	for (table, column) in [
		("core_blob_uploads", "purpose"),
		("core_blobs", "storage_generation"),
		("core_blob_deletions", "deletion_generation"),
	] {
		assert!(present(table, column).await, "{table}.{column}");
	}
}

/// ADR 0255: 0329 adds capture provenance, Checkpoint Tree outputs,
/// versions under construction, materialize commands and pinned checkpoint
/// waits. Its CHECKs refuse inconsistent trees and commands; reversal refuses
/// an undrained materialize command or version under construction (an older
/// binary cannot parse the one and would publish the other) and otherwise
/// round-trips.
#[rstest]
#[tokio::test]
async fn checkpoint_trees_refuse_inconsistent_rows_and_an_undrained_downgrade(
	#[future] fresh_database: MigrationFixture,
) {
	// Arrange
	let fixture = fresh_database.await;
	fixture.migrate().await;
	fixture.tenant_root("acme").await;
	let space = fixture.scratch_space("acme").await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let migration =
		FilesystemSource::new(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"))
			.get_migration("execution", "0329_checkpoint_trees")
			.await
			.unwrap();
	let node = aidash_domain::nodes::NodeName::derived("acme").to_string();
	let (layer, base, task, thread, checkpoint) = (
		Uuid::new_v4(),
		Uuid::new_v4(),
		Uuid::new_v4(),
		Uuid::new_v4(),
		Uuid::new_v4(),
	);
	let mut tx = aidash_server::database::scope::begin_fixture_deployment(&pool)
		.await
		.unwrap();
	sqlx::query("INSERT INTO threads (id,tenant,node,title,revision,scratch_space_id,created_by) VALUES ($1,'acme',$2,'Trees',1,$3,'alice')").bind(thread).bind(&node).bind(space).execute(&mut *tx).await.unwrap();
	sqlx::query("INSERT INTO tasks (id,tenant,thread_id,title,description,status,revision,created_by) VALUES ($1,'acme',$2,'Trees','Fixture','COMPLETED',1,'alice')").bind(task).bind(thread).execute(&mut *tx).await.unwrap();
	sqlx::query("INSERT INTO execution_space_base_versions (id,tenant,scratch_space_id,digest,manifest_bytes,is_current,created_at) VALUES ($1,'acme',$2,$3,0,true,now())").bind(base).bind(space).bind(format!("sha256:{}","ab".repeat(32))).execute(&mut *tx).await.unwrap();
	sqlx::query("INSERT INTO execution_task_layers (id,tenant,scratch_space_id,task_id,task_generation,base_version_id,storage_bytes,last_active_at) VALUES ($1,'acme',$2,$3,1,$4,21474836480,now())").bind(layer).bind(space).bind(task).bind(base).execute(&mut *tx).await.unwrap();
	sqlx::query("INSERT INTO execution_layer_checkpoints (id,tenant,scratch_space_id,layer_id,task_generation,ended_at,state,digest,kind,position,input_base_version_id,derivation_format_version,archive_bytes,capture_task_generation) VALUES ($1,'acme',$2,$3,1,now(),'saved',$4,'copy',1,$5,1,10,1)").bind(checkpoint).bind(space).bind(layer).bind(format!("sha256:{}","cd".repeat(32))).bind(base).execute(&mut *tx).await.unwrap();
	tx.commit().await.unwrap();
	let refused = |statement: &'static str, guard: &'static str| {
		let pool = pool.clone();
		async move {
			let mut tx = aidash_server::database::scope::begin_fixture_deployment(&pool)
				.await
				.unwrap();
			let error = sqlx::query(statement)
				.bind(checkpoint)
				.bind(space)
				.bind(layer)
				.execute(&mut *tx)
				.await
				.unwrap_err();
			assert!(error.to_string().contains(guard), "{guard}: {error}");
		}
	};

	// Act + Assert: inconsistent trees, versions and commands are refused.
	refused(
		"UPDATE execution_layer_checkpoints SET materialization_state = 'ready' WHERE id = $1 AND scratch_space_id = $2 AND layer_id = $3",
		"execution_layer_checkpoints_materialization_ready",
	)
	.await;
	refused(
		"UPDATE execution_layer_checkpoints SET materialization_error_kind = 'archive' WHERE id = $1 AND scratch_space_id = $2 AND layer_id = $3",
		"execution_layer_checkpoints_materialization_error",
	)
	.await;
	refused(
		"UPDATE execution_layer_checkpoints SET state = 'missing', digest = NULL, materialization_state = 'pending' WHERE id = $1 AND scratch_space_id = $2 AND layer_id = $3",
		"execution_layer_checkpoints_materialization_",
	)
	.await;
	refused(
		"UPDATE execution_space_base_versions SET constructing_for = $1 WHERE scratch_space_id = $2 AND is_current AND $3::uuid IS NOT NULL",
		"execution_space_base_versions_constructing",
	)
	.await;
	refused(
		"INSERT INTO execution_task_layer_commands (id,tenant,scratch_space_id,layer_id,command,attempts,next_attempt_at,created_at,command_kind) VALUES (gen_random_uuid(),'acme',$2,$3,'{\"MaterializeCheckpoint\":{\"checkpoint_id\":\"00000000-0000-0000-0000-000000000000\"}}',0,now(),now(),'materialize_checkpoint') RETURNING $1::uuid",
		"execution_task_layer_commands_kind",
	)
	.await;
	refused(
		"INSERT INTO execution_task_layer_commands (id,tenant,scratch_space_id,layer_id,command,attempts,next_attempt_at,created_at,claim_token,claim_expires_at) VALUES (gen_random_uuid(),'acme',$2,$3,'\"ForgetLayer\"',0,now(),now(),$1,now())",
		"execution_task_layer_commands_kind",
	)
	.await;

	// A wait names a checkpoint of its own Tenant only, and keeps its Tenant
	// when that checkpoint goes (ADR 0040).
	fixture.tenant_root("other").await;
	let other_space = fixture.scratch_space("other").await;
	let other_node = aidash_domain::nodes::NodeName::derived("other").to_string();
	let (other_thread, other_task, dropped) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
	let mut tx = aidash_server::database::scope::begin_fixture_deployment(&pool)
		.await
		.unwrap();
	sqlx::query("INSERT INTO threads (id,tenant,node,title,revision,scratch_space_id,created_by) VALUES ($1,'other',$2,'Trees',1,$3,'alice')").bind(other_thread).bind(&other_node).bind(other_space).execute(&mut *tx).await.unwrap();
	sqlx::query("INSERT INTO tasks (id,tenant,thread_id,title,description,status,revision,created_by) VALUES ($1,'other',$2,'Trees','Fixture','COMPLETED',1,'alice')").bind(other_task).bind(other_thread).execute(&mut *tx).await.unwrap();
	sqlx::query("INSERT INTO execution_layer_checkpoints (id,tenant,scratch_space_id,layer_id,task_generation,ended_at,state,kind,position,capture_task_generation) VALUES ($1,'acme',$2,$3,1,now(),'missing','copy',2,1)").bind(dropped).bind(space).bind(layer).execute(&mut *tx).await.unwrap();
	let wait = "INSERT INTO execution_task_capacity_waits (task_id,tenant,since,reason,kind,checkpoint_id) VALUES ($1,$2,now(),'Fixture','checkpoint',$3)";
	sqlx::query(wait)
		.bind(task)
		.bind("acme")
		.bind(dropped)
		.execute(&mut *tx)
		.await
		.unwrap();
	sqlx::query("DELETE FROM execution_layer_checkpoints WHERE id = $1")
		.bind(dropped)
		.execute(&mut *tx)
		.await
		.unwrap();
	let kept: (String, Option<Uuid>) = sqlx::query_as(
		"DELETE FROM execution_task_capacity_waits WHERE task_id = $1 RETURNING tenant, checkpoint_id",
	)
	.bind(task)
	.fetch_one(&mut *tx)
	.await
	.unwrap();
	assert_eq!(kept, ("acme".to_owned(), None));
	tx.commit().await.unwrap();
	let mut tx = aidash_server::database::scope::begin_fixture_deployment(&pool)
		.await
		.unwrap();
	let error = sqlx::query(wait)
		.bind(other_task)
		.bind("other")
		.bind(checkpoint)
		.execute(&mut *tx)
		.await
		.unwrap_err();
	assert!(
		error
			.to_string()
			.contains("execution_task_capacity_waits_checkpoint_fk"),
		"{error}"
	);
	drop(tx);

	// A queued materialize command and a version under construction each
	// refuse the downgrade without changing anything.
	let command = format!(
		"INSERT INTO execution_task_layer_commands (id,tenant,scratch_space_id,layer_id,command,attempts,next_attempt_at,created_at,command_kind,checkpoint_id) VALUES (gen_random_uuid(),'acme',$2,$3,'{{\"MaterializeCheckpoint\":{{\"checkpoint_id\":\"{checkpoint}\"}}}}',0,now(),now(),'materialize_checkpoint',$1)"
	);
	let undrained = [
		(
			command,
			"DELETE FROM execution_task_layer_commands WHERE checkpoint_id = $1 AND scratch_space_id = $2 AND layer_id = $3".to_owned(),
			"checkpoint_trees_commands_require_drain",
		),
		(
			"INSERT INTO execution_space_base_versions (id,tenant,scratch_space_id,digest,manifest_bytes,is_current,created_at,constructing_for) SELECT gen_random_uuid(),'acme',$2,'sha256:' || repeat('ef', 32),0,false,now(),$1 WHERE $3::uuid IS NOT NULL".to_owned(),
			"DELETE FROM execution_space_base_versions WHERE constructing_for = $1 AND scratch_space_id = $2 AND $3::uuid IS NOT NULL".to_owned(),
			"checkpoint_trees_versions_require_drain",
		),
	];
	let mut executor = DatabaseMigrationExecutor::new(fixture.connection.clone());
	for (insert, delete, guard) in &undrained {
		for statement in [insert, delete] {
			if statement == delete {
				let before = recorded_keys(&fixture.connection).await;
				let error = executor
					.rollback_migrations(std::slice::from_ref(&migration))
					.await
					.unwrap_err();
				assert!(error.to_string().contains(guard), "{guard}: {error}");
				assert_eq!(recorded_keys(&fixture.connection).await, before);
			}
			let mut tx = aidash_server::database::scope::begin_fixture_deployment(&pool)
				.await
				.unwrap();
			sqlx::query(statement)
				.bind(checkpoint)
				.bind(space)
				.bind(layer)
				.execute(&mut *tx)
				.await
				.unwrap();
			tx.commit().await.unwrap();
		}
	}

	// Drained, the migration reverses and applies again.
	executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap();
	let present = |table: &'static str, column: &'static str| {
		let pool = pool.clone();
		async move {
			sqlx::query_scalar::<_, bool>(
				"SELECT EXISTS (SELECT 1 FROM information_schema.columns \
				 WHERE table_schema = 'public' AND table_name = $1 AND column_name = $2)",
			)
			.bind(table)
			.bind(column)
			.fetch_one(&pool)
			.await
			.unwrap()
		}
	};
	let columns = [
		("execution_layer_checkpoints", "input_base_version_id"),
		("execution_layer_checkpoints", "materialization_state"),
		(
			"execution_layer_checkpoints",
			"output_effective_work_version_id",
		),
		("execution_space_base_versions", "constructing_for"),
		("execution_task_layer_commands", "command_kind"),
		("execution_task_layer_commands", "claim_token"),
		("execution_task_capacity_waits", "checkpoint_id"),
		("execution_layer_captures", "space_ancestor_id"),
		("execution_layer_captures", "patch_version_id"),
	];
	for (table, column) in columns {
		assert!(!present(table, column).await, "{table}.{column}");
	}
	executor.apply_migrations(&[migration]).await.unwrap();
	for (table, column) in columns {
		assert!(present(table, column).await, "{table}.{column}");
	}
	let state: String = sqlx::query_scalar(
		"SELECT materialization_state FROM execution_layer_checkpoints WHERE id = $1",
	)
	.bind(checkpoint)
	.fetch_one(&pool)
	.await
	.unwrap();
	assert_eq!(
		state, "not_requested",
		"existing checkpoints start unrequested"
	);
}

#[rstest]
#[tokio::test]
async fn complete_baseline_reverses_and_reapplies_through_the_management_graph(
	#[future] fresh_database: MigrationFixture,
) {
	// Arrange
	let fixture = fresh_database.await;
	fixture.migrate().await;
	assert_baseline_seed_data(&fixture.connection).await;
	let before = recorded_keys(&fixture.connection).await;
	let mut command = deployment_command(&fixture.url, fixture.directory.path());
	command.args(["migrate", "operations", "zero"]);
	// Act
	let output = tokio::time::timeout(REVERSE_TO_ZERO, command.output())
		.await
		.unwrap()
		.unwrap();
	// Assert: every physical migration and state snapshot is reversed, then the
	// same history can build a fresh schema again without changing its identities.
	assert!(
		output.status.success(),
		"{}\n{}",
		String::from_utf8_lossy(&output.stdout),
		String::from_utf8_lossy(&output.stderr)
	);
	assert!(recorded_keys(&fixture.connection).await.is_empty());
	let tables = fixture
		.connection
		.fetch_all(
			&Query::select()
				.column(Alias::new("tablename"))
				.from((Alias::new("pg_catalog"), Alias::new("pg_tables")))
				.and_where(Expr::col(Alias::new("schemaname")).eq("public"))
				.to_string(PostgresQueryBuilder),
			vec![],
		)
		.await
		.unwrap();
	assert_eq!(tables.len(), 1);
	assert_eq!(
		tables[0].get::<String>("tablename").unwrap(),
		"reinhardt_migrations"
	);
	let extensions = fixture
		.connection
		.fetch_all(
			&Query::select()
				.column(Alias::new("extname"))
				.from((Alias::new("pg_catalog"), Alias::new("pg_extension")))
				.and_where(Expr::col(Alias::new("extname")).eq("pg_jsonschema"))
				.to_string(PostgresQueryBuilder),
			vec![],
		)
		.await
		.unwrap();
	assert!(extensions.is_empty());
	fixture.migrate().await;
	assert_eq!(recorded_keys(&fixture.connection).await, before);
	assert_baseline_seed_data(&fixture.connection).await;
}

async fn assert_baseline_seed_data(connection: &BackendConnection) {
	let barrier = connection
		.fetch_all(
			&Query::select()
				.column(Alias::new("singleton"))
				.expr_as(
					Expr::col(Alias::new("transaction_id")).is_null(),
					Alias::new("unlocked"),
				)
				.column(Alias::new("commit_epoch"))
				.from((Alias::new("public"), Alias::new("atomic_gate")))
				.to_string(PostgresQueryBuilder),
			vec![],
		)
		.await
		.unwrap();
	assert_eq!(barrier.len(), 1);
	assert!(barrier[0].get::<bool>("singleton").unwrap());
	assert!(barrier[0].get::<bool>("unlocked").unwrap());
	assert_eq!(barrier[0].get::<i64>("commit_epoch").unwrap(), 0);
	// The baseline seeds the Marketplace compatibility gate, which
	// marketplace/0008 later removes with its table.
	let gate = connection
		.fetch_all(
			&Query::select()
				.expr_as(
					Expr::cust("to_regclass('public.marketplace_gate') IS NULL"),
					Alias::new("absent"),
				)
				.to_string(PostgresQueryBuilder),
			vec![],
		)
		.await
		.unwrap();
	assert_eq!(gate.len(), 1);
	assert!(gate[0].get::<bool>("absent").unwrap());
}

#[rstest]
#[case::nel("\u{85}")]
#[case::ls("\u{2028}")]
#[case::ps("\u{2029}")]
#[case::vertical_tab("\u{b}")]
#[case::form_feed("\u{c}")]
#[case::carriage_return("\r")]
#[tokio::test]
async fn escaped_whitespace_checks_still_reject_blank_content(
	#[future] fresh_database: MigrationFixture,
	#[case] whitespace: &str,
) {
	// Arrange: SQL source uses escapes, while the row contains the actual character.
	let fixture = fresh_database.await;
	fixture.migrate().await;
	let _lease = DatabaseConnectionLease::register(fixture.connection.clone()).unwrap();
	fixture.tenant_root("acme").await;
	let scratch_space_id = fixture.scratch_space("acme").await;
	let workspace = direct_thread(scratch_space_id, whitespace);
	// Act
	let error = try_insert_direct_thread(&fixture.connection, &workspace)
		.await
		.unwrap_err();
	// Assert: retain PostgreSQL's frozen nonblank constraint, not only model validation.
	assert!(error.to_string().contains("threads_content"), "{error}");
}

#[rstest]
#[tokio::test]
async fn subsequent_native_migrations_can_rollback_to_the_complete_baseline(
	#[future] fresh_database: MigrationFixture,
) {
	// Arrange: generated operations after the baseline retain normal native reversal.
	let fixture = fresh_database.await;
	fixture.migrate().await;
	let before = recorded_keys(&fixture.connection).await;
	let baseline = FilesystemSource::new(fixture.directory.path().join("migrations"))
		.all_migrations()
		.await
		.unwrap();
	let marketplace_head = single_app_head(&baseline, "marketplace");
	let probe_name = format!(
		"{:04}_reversible_probe",
		next_migration_prefix(&baseline, "marketplace")
	);
	std::fs::write(
		fixture
			.directory
			.path()
			.join(format!("migrations/marketplace/{probe_name}.rs")),
		format!(
			r#"
// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;
use reinhardt::db::migrations::FieldType;
pub(super) fn migration() -> Migration {{
    Migration::new("{probe_name}", "marketplace")
        .add_dependency("marketplace", "{marketplace_head}")
        .add_operation(Operation::CreateTable {{
            name: "rollback_probe".to_string(),
            columns: vec![ColumnDefinition::new("id", FieldType::Integer).with_primary_key(true)],
            constraints: vec![], without_rowid: None, interleave_in_parent: None, partition: None,
        }})
}}
"#
		),
	)
	.unwrap();
	fixture.migrate().await;
	let extended = recorded_keys(&fixture.connection).await;
	assert_eq!(extended.len(), before.len() + 1);
	assert!(extended.contains(&("marketplace".into(), probe_name)));
	let mut command = deployment_command(&fixture.url, fixture.directory.path());
	command.args(["migrate", "marketplace", &marketplace_head]);
	// Act
	let output = tokio::time::timeout(Duration::from_secs(35), command.output())
		.await
		.unwrap()
		.unwrap();
	// Assert
	assert!(
		output.status.success(),
		"{}\n{}",
		String::from_utf8_lossy(&output.stdout),
		String::from_utf8_lossy(&output.stderr)
	);
	assert_eq!(recorded_keys(&fixture.connection).await, before);
	let pool = fixture.connection.into_postgres().unwrap();
	let query = Query::select()
		.column(Alias::new("tablename"))
		.from((Alias::new("pg_catalog"), Alias::new("pg_tables")))
		.and_where(Expr::col(Alias::new("schemaname")).eq("public"))
		.and_where(Expr::col(Alias::new("tablename")).eq("rollback_probe"))
		.to_string(PostgresQueryBuilder);
	let tables: Vec<String> = sqlx::query_scalar(&query).fetch_all(&pool).await.unwrap();
	assert!(
		tables.is_empty(),
		"the reversible migration's table must be removed"
	);
}

async fn contract_accepts(pool: &PgPool, function: &str, values: Vec<serde_json::Value>) -> bool {
	use reinhardt::query::IntoIden;
	let query = Query::select()
		.expr(reinhardt::query::SimpleExpr::FunctionCall(
			Alias::new(function).into_iden(),
			values
				.into_iter()
				.map(|v| match v {
					serde_json::Value::String(text) => Expr::value(text).into(),
					value => Expr::value(value).into(),
				})
				.collect(),
		))
		.to_string(PostgresQueryBuilder);
	sqlx::query_scalar(&query).fetch_one(pool).await.unwrap()
}

async fn constraint_definition(pool: &PgPool, name: &str) -> String {
	use reinhardt::query::IntoIden;
	let query = Query::select()
		.expr(reinhardt::query::SimpleExpr::FunctionCall(
			Alias::new("pg_get_constraintdef").into_iden(),
			vec![Expr::col("oid").into()],
		))
		.from(Alias::new("pg_constraint"))
		.and_where(Expr::col("conname").eq(name))
		.to_string(PostgresQueryBuilder);
	sqlx::query_scalar(&query).fetch_one(pool).await.unwrap()
}

#[rstest]
#[tokio::test]
async fn compaction_storage_cutover_preserves_approval_tables_and_reverses(
	#[future] fresh_database: MigrationFixture,
) {
	let fixture = fresh_database.await;
	fixture.migrate().await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	for (name, exists) in [
		("decision_states", false),
		("decision_outcomes", false),
		("generation_compaction_usage", false),
		("decision_attempts", true),
		("decision_evidence", true),
	] {
		let actual: Option<String> = sqlx::query_scalar("SELECT to_regclass($1)::text")
			.bind(format!("public.{name}"))
			.fetch_one(&pool)
			.await
			.unwrap();
		assert_eq!(actual.is_some(), exists, "{name}");
	}
	for (table, column, exists) in [
		("generation_budgets", "compaction_calls", false),
		("generation_budgets", "compaction_call_limit", false),
		("generation_policies", "allocated_compaction_calls", false),
		("generation_budgets", "embedding_calls", true),
		("generation_budgets", "summary_calls", false),
	] {
		let actual: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM information_schema.columns WHERE table_schema = 'public' AND table_name = $1 AND column_name = $2)",
        )
        .bind(table)
        .bind(column)
        .fetch_one(&pool)
        .await
        .unwrap();
		assert_eq!(actual, exists, "{table}.{column}");
	}
	let history =
		FilesystemSource::new(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"))
			.all_migrations()
			.await
			.unwrap();
	let state = migration_in(
		&history,
		"execution",
		"0124_remove_compaction_decision_storage_state",
	);
	let database = migration_in(
		&history,
		"execution",
		"0123_remove_compaction_decision_storage",
	);
	let generated_state = migration_in(
		&history,
		"execution",
		"0126_remove_generated_compaction_state",
	);
	let generated_database =
		migration_in(&history, "execution", "0125_remove_generated_compaction");
	// Their reversals recreate foreign keys to `runs`.
	let mut executor = reverse_task_executions(&fixture, history).await;
	executor
		.rollback_migrations(&[database, state, generated_database, generated_state])
		.await
		.unwrap();
	for name in [
		"decision_states",
		"decision_outcomes",
		"generation_compaction_usage",
	] {
		let actual: Option<String> = sqlx::query_scalar("SELECT to_regclass($1)::text")
			.bind(format!("public.{name}"))
			.fetch_one(&pool)
			.await
			.unwrap();
		assert!(actual.is_some(), "{name}");
		let protected: bool = sqlx::query_scalar(
			"SELECT relrowsecurity AND relforcerowsecurity FROM pg_class WHERE oid = to_regclass($1)",
		)
		.bind(format!("public.{name}"))
		.fetch_one(&pool)
		.await
		.unwrap();
		assert!(protected, "{name} must restore row security");
		let default: Option<String> = sqlx::query_scalar(
			"SELECT column_default FROM information_schema.columns WHERE table_schema = 'public' AND table_name = $1 AND column_name = 'created_at'",
		)
		.bind(name)
		.fetch_one(&pool)
		.await
		.unwrap();
		assert!(
			default.is_some(),
			"{name} must restore its creation timestamp default"
		);
	}
	assert!(
		constraint_definition(&pool, "decision_outcome_run")
			.await
			.contains("FOREIGN KEY (tenant, run_id)")
	);
}

#[rstest]
#[tokio::test]
async fn generated_summary_storage_cutover_reverses(#[future] fresh_database: MigrationFixture) {
	let fixture = fresh_database.await;
	fixture.migrate().await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let present: Option<String> =
		sqlx::query_scalar("SELECT to_regclass('public.generation_summary_usage')::text")
			.fetch_one(&pool)
			.await
			.unwrap();
	assert!(present.is_none());
	let history =
		FilesystemSource::new(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"))
			.all_migrations()
			.await
			.unwrap();
	let database = migration_in(&history, "execution", "0127_remove_generated_summary");
	let state = migration_in(&history, "execution", "0128_remove_generated_summary_state");
	// Its reversal recreates a foreign key to `runs`.
	let mut executor = reverse_task_executions(&fixture, history).await;
	executor
		.rollback_migrations(&[database, state])
		.await
		.unwrap();
	let protected: bool = sqlx::query_scalar("SELECT relrowsecurity AND relforcerowsecurity FROM pg_class WHERE oid = to_regclass('public.generation_summary_usage')").fetch_one(&pool).await.unwrap();
	assert!(protected);
	let default: Option<String> = sqlx::query_scalar("SELECT column_default FROM information_schema.columns WHERE table_schema = 'public' AND table_name = 'generation_summary_usage' AND column_name = 'created_at'").fetch_one(&pool).await.unwrap();
	assert!(default.is_some());
	assert!(
		constraint_definition(&pool, "generation_summary_usage_run_id_fkey")
			.await
			.contains("FOREIGN KEY (tenant, run_id)")
	);
}

#[rstest]
#[tokio::test]
async fn registry_upgrade_keeps_existing_compaction_decider(
	#[future] fresh_database: MigrationFixture,
) {
	let fixture = fresh_database.await;
	fixture
		.migrate_before_goals(&[
			("registry", "0065_agent_default_removals"),
			("registry", "0066_native_context_recovery"),
			("registry", "0067_optional_memory_roles"),
			("registry", "0068_reject_new_compaction_deciders"),
			// Depends on 0068 and replaces the descriptor contract it reads.
			("registry", "0069_schedule_tools"),
			("registry", "0070_remove_package_index_draft_bindings"),
			("registry", "0071_execution_pod_tools"),
			(
				"registry",
				"0072_remove_agent_external_service_draft_bindings",
			),
			("registry", "0073_agent_plugin_server_secrets"),
			// Depends on 0069 and wraps the same descriptor contract.
			("registry", "0074_remove_research_providers"),
			("registry", "0075_harness_contract_structured4"),
			("registry", "0076_delete_subnode_tool"),
			("registry", "0077_tool_parallelism_64"),
			("registry", "0078_duty_tools"),
			("registry", "0079_workbench_input_bytes"),
			("registry", "0080_node_tools"),
			("workspaces", "0049_threads"),
			("workspaces", "0050_threads_state"),
			("workspaces", "0060_duty_template"),
			("workspaces", "0061_duty_template_check"),
			("workspaces", "0062_task_duty_script"),
			("workspaces", "0063_duty_deliveries"),
			("workspaces", "0064_duty_deliveries_row_level_security"),
			("workspaces", "0065_duty_pending_events"),
			("workspaces", "0066_deleted_duty_flow_ancestry"),
			("workspaces", "0067_task_duty_start"),
			("workspaces", "0068_task_models"),
			("workspaces", "0071_node_scratch_spaces"),
			("workspaces", "0072_default_scratch_index"),
			("workspaces", "0073_thread_scratch_wipes"),
			("workspaces", "0074_conducted_threads"),
			("workspaces", "0075_thread_card_number_index"),
			("workspaces", "0076_thread_topology"),
			("workspaces", "0077_nested_threads"),
			("workspaces", "0078_saved_topology"),
			("workspaces", "0079_duty_topology"),
			("workspaces", "0080_duty_team_choice"),
			("workspaces", "0081_node_handoffs"),
			("workspaces", "0082_nested_threads_state"),
			("workspaces", "0083_thread_root_failed_at"),
			("workspaces", "0084_duty_scratch_space"),
			("workspaces", "0085_conducted_task_plan"),
			("workspaces", "0086_duty_plan_waits"),
			("workspaces", "0087_task_plan_revisions"),
			("workspaces", "0088_node_handoff_cards"),
			("workspaces", "0089_task_plan_node_stops"),
			("workspaces", "0090_nested_task_plan_threads"),
			("workspaces", "0091_thread_queue_limits"),
			("workspaces", "0092_thread_queue_limits_row_level_security"),
			("workspaces", "0093_duty_scratch_space_halt"),
			("workspaces", "0094_task_work_queue_item"),
			("workspaces", "0095_drop_unreadable_topologies"),
			("workspaces", "0096_external_agent_findings_requirements"),
			("workspaces", "0097_playbooks"),
			("workspaces", "0098_duty_playbook_halt"),
			("workspaces", "0136_webhook_secret_version"),
			("workspaces", "0137_merge_webhook_secrets_and_findings"),
			("workspaces", "0138_webhook_secret_deletions"),
			("workspaces", "0139_durable_event_intake"),
			("workspaces", "0140_durable_event_intake_checks"),
			("workspaces", "0141_tenant_references"),
			("workspaces", "0074_task_outcome"),
			("workspaces", "0075_model_relations"),
			("workspaces", "0076_task_directive_requirements"),
			("workspaces", "0142_merge_topology_and_model_relations"),
			(
				"workspaces",
				"0143_merge_topology_and_task_directive_requirements",
			),
			("workspaces", "0144_thread_card_relation"),
			("workspaces", "0145_drop_task_plan_node_stops"),
			("workspaces", "0146_scratch_space_heartbeats"),
			("workspaces", "0147_collections"),
			("workspaces", "0148_collections_row_level_security"),
			("workspaces", "0149_collections_state"),
			("workspaces", "0150_app_aidash_data"),
			("workspaces", "0151_app_aidash_data_row_level_security"),
			("workspaces", "0152_app_aidash_data_state"),
			("workspaces", "0153_merge_heartbeats_and_app_data"),
			("workspaces", "0154_task_abandoned_by_run"),
			("workspaces", "0155_deliverable_lineage_taint"),
			("workspaces", "0156_queue_limit_tombstones"),
			("workspaces", "0157_task_updated_at"),
			("execution", "0148_threads"),
			("execution", "0149_threads_state"),
			("execution", "0150_task_executions"),
			("execution", "0151_task_executions_state"),
			("execution", "0152_stint_leases"),
			("execution", "0153_area_queue_sleep"),
			("execution", "0154_worker_stints"),
			("execution", "0155_model_calls"),
			("execution", "0156_model_call_state"),
			("execution", "0157_stdio_session_recheck"),
			("execution", "0160_stdio_session_model_state"),
			("execution", "0161_generation_subnode_cleanup"),
			("execution", "0162_scope_host_debits"),
			("execution", "0163_scope_host_debit_state"),
			("execution", "0164_model_call_recovery"),
			("execution", "0165_background_time_limit"),
			("execution", "0166_scope_connection_debits"),
			("execution", "0167_activation_stream_position"),
			("execution", "0168_activation_stream_model_state"),
			("execution", "0169_auxiliary_dispatch_deployment"),
			("execution", "0170_setting_requests"),
			("execution", "0171_setting_requests_state"),
			("execution", "0172_artifact_file_retention"),
			("execution", "0185_handover_previews"),
			("execution", "0186_handover_previews_state"),
			("execution", "0187_plugin_data_file_count"),
			("execution", "0197_unorder_runs"),
			("execution", "0198_unordered_run_bindings"),
			("execution", "0199_unpin_live_previews"),
			("execution", "0200_detach_run_area_bindings"),
			("execution", "0201_retire_area_holds"),
			("execution", "0202_tus_uploads"),
			("execution", "0203_tus_upload_model_state"),
			("execution", "0204_drive_copy_contract"),
			("execution", "0205_capacity_limits"),
			("execution", "0206_capacity_limits_state"),
			("execution", "0207_dependency_outages"),
			("execution", "0208_dependency_outages_state"),
			("execution", "0220_drive_read_dependencies"),
			("execution", "0221_drive_read_dependencies_state"),
			("execution", "0225_task_execution_pods"),
			("execution", "0226_task_execution_pod_state"),
			("execution", "0235_task_layer_fold"),
			("execution", "0236_task_layer_fold_state"),
			("execution", "0237_completion_fold_leftovers"),
			("execution", "0238_completion_fold_leftovers_state"),
			("execution", "0209_reopen_judge"),
			("execution", "0210_conducted_members"),
			("execution", "0211_question_recipient"),
			("execution", "0212_conducted_members_state"),
			("execution", "0213_addressed_question_run_scope"),
			("execution", "0239_merge_topology_and_task_layers"),
			("execution", "0239_completion_attachment_limits"),
			("execution", "0240_generation_actual_usage"),
			("execution", "0241_generation_actual_usage_state"),
			("execution", "0242_external_agent_history"),
			("execution", "0243_external_agent_history_state"),
			("execution", "0244_external_agent_sign_in"),
			("execution", "0245_external_agent_sign_in_state"),
			("execution", "0246_model_relations"),
			("execution", "0246_merge_topology_and_actual_usage"),
			("execution", "0247_task_layer_sources"),
			("execution", "0248_task_layer_release"),
			("execution", "0249_task_capacity_waits"),
			("execution", "0250_invocation_unrecorded"),
			("execution", "0251_invocation_unrecorded_state"),
			("execution", "0252_task_layer_unsaved"),
			("execution", "0253_inference_attempt_throttle"),
			("execution", "0254_task_pod_reservation"),
			("execution", "0255_task_capacity_wait_kind"),
			("execution", "0256_subnode_journal"),
			("execution", "0274_execution_cell_keys"),
			("execution", "0275_merge_subnode_journal_and_cells"),
			("execution", "0284_workload_egress_credentials"),
			("execution", "0285_gateway_row_locks"),
			("execution", "0286_merge_collaboration_execution_heads"),
			("execution", "0287_subnode_journal_index_state"),
			("execution", "0288_subnode_journal_primary_key_state"),
			("execution", "0289_journal_and_egress_constraint_state"),
			("execution", "0290_remote_preview_read_locks"),
			("execution", "0291_journal_tenant_roots"),
			("execution", "0292_egress_service_version"),
			("execution", "0293_egress_attachment_deadline"),
			("execution", "0294_task_layer_captures"),
			("execution", "0295_task_layer_captures_state"),
			("execution", "0296_tenant_references"),
			("execution", "0297_task_layer_storage"),
			("execution", "0298_merge_topology_and_model_relations"),
			("execution", "0299_task_layer_preservation_blocked"),
			("execution", "0247_external_agent_exchange_tenant"),
			("execution", "0300_merge_topology_and_external_agent_tenant"),
			("execution", "0301_layer_capture_relation"),
			("execution", "0302_egress_credential_relations"),
			("execution", "0303_provider_usage"),
			("execution", "0304_provider_usage_state"),
			("execution", "0303_context_journals"),
			("execution", "0303_task_pod_base_update"),
			("execution", "0304_context_journals_state"),
			("execution", "0301_task_layer_state_machines"),
			("execution", "0302_task_layer_state_machines_state"),
			("execution", "0303_task_layer_copy_and_fold"),
			("execution", "0304_task_layer_copy_and_fold_state"),
			("execution", "0305_event_publication"),
			("execution", "0306_upload_transfer_leases"),
			("execution", "0307_placement_wait_indexes"),
			("execution", "0308_placement_wait_fence"),
			("execution", "0303_cache_diagnostics"),
			("execution", "0304_cache_retention"),
			("execution", "0309_merge_placement_and_cache"),
			("execution", "0310_ask_delivery"),
			("execution", "0310_merge_placement_and_journals"),
			("execution", "0310_merge_task_pod_base_update"),
			("execution", "0310_run_causes"),
			("execution", "0311_run_leases"),
			("execution", "0312_run_inbox_heads"),
			("execution", "0313_card_heads"),
			("execution", "0314_settle_requests"),
			("execution", "0315_trigger_locks"),
			("execution", "0316_card_effects"),
			("execution", "0317_run_interventions"),
			("execution", "0318_merge_runner_and_card_writer"),
			("execution", "0319_merge_interventions_and_runner"),
			("execution", "0320_merge_ask_delivery"),
			("execution", "0321_merge_context_journals"),
			("execution", "0322_merge_provider_usage"),
			("execution", "0323_task_settlements"),
			("execution", "0324_external_agent_profile_holds"),
			("execution", "0325_external_agent_profile_holds_state"),
			("execution", "0326_settle_wait_state"),
			("execution", "0327_conductor_request_ledgers"),
			("execution", "0328_blob_deletion_fencing"),
			("execution", "0329_checkpoint_trees"),
			("execution", "0330_checkpoint_trees_state"),
			("execution", "0331_activation_wake_schedule"),
			("execution", "0332_card_judge_requests"),
			("execution", "0333_drive_job_staging"),
			("execution", "0334_drive_job_staging_state"),
			("execution", "0335_journal_maintenance"),
			("execution", "0336_cancelled_failure_delivery_backoff"),
			("execution", "0337_pod_heartbeats"),
			("execution", "0338_staging_claims"),
			("execution", "0339_pinned_definition_locks"),
			("identity", "0110_threads"),
			("identity", "0111_thread_member_policy"),
			("identity", "0112_budget_lineage"),
			("identity", "0113_budget_notice_delivery"),
			("identity", "0114_policy_revision_backfill"),
			("identity", "0115_suspension_resume_refusal"),
			("identity", "0118_mcp_client_sign_in"),
			("identity", "0119_model_approval_scope"),
			("identity", "0120_oauth_client_provider"),
			("identity", "0124_site_signins"),
			("identity", "0125_site_signins_rls"),
			("identity", "0126_site_signins_state"),
			("identity", "0127_tenant_embedding_settings"),
			("identity", "0128_tenant_embedding_settings_rls"),
			("identity", "0129_tenant_embedding_settings_guard"),
			("knowledge", "0058_threads"),
			("knowledge", "0059_threads_state"),
			("knowledge", "0060_engine_job_error_detail"),
			("knowledge", "0061_keyless_openai_compatible"),
			("knowledge", "0062_thread_index_fallback"),
			("knowledge", "0063_deletion_marks"),
			("knowledge", "0064_memory_read_source_lifetime"),
			("federation", "0030_threads"),
			("federation", "0031_transaction_parts"),
			("federation", "0032_transaction_parts_state"),
			("registry", "0081_thread_tools"),
			("registry", "0082_thread_source_scope"),
			("registry", "0083_keyless_openai_compatible"),
			("registry", "0084_optional_agent_model"),
			("registry", "0084_setting_request_descriptor"),
			("registry", "0085_configurator_tools"),
			("registry", "0086_configurator_review_tool"),
			("registry", "0087_configurator_scratch_tool"),
			("registry", "0095_browser_tools"),
			("registry", "0096_model_config_keys"),
			("registry", "0097_remove_plugin_and_completion_limits"),
			("registry", "0098_prune_definition_fields"),
			("registry", "0099_thread_target_kinds"),
			("registry", "0100_registry_kind_check"),
			("registry", "0101_registry_kind_state"),
			("registry", "0102_thread_target_kind_state"),
			("registry", "0103_reference_document_texts"),
			("registry", "0104_reference_document_text_state"),
			("registry", "0105_task_outcome_tool"),
			("registry", "0106_reply_room"),
			("registry", "0107_reply_room_state"),
			("registry", "0105_conductor_tools"),
			("registry", "0106_saved_topologies"),
			("registry", "0107_saved_topology_state"),
			("registry", "0108_agent_resource_kind_state"),
			("registry", "0109_preinstalled_integrations"),
			("registry", "0110_web_request_descriptor"),
			("registry", "0111_document_descriptors"),
			("registry", "0112_builtin_skill_removals"),
			("registry", "0113_task_plan_tools"),
			("registry", "0114_external_agent_kind"),
			("registry", "0115_external_agent_kind_state"),
			("registry", "0116_team_stop_tool"),
		])
		.await;
	fixture.tenant_root("acme").await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let entries: Vec<serde_json::Value> = serde_json::from_str(include_str!(
		"../../../../../tests/fixtures/builtin_seed_develop_7abdf5.json"
	))
	.unwrap();
	let decider = entries
		.into_iter()
		.find(|entry| entry["id"] == "aidash.compaction-decider")
		.unwrap();
	let mut tx = aidash_server::database::scope::begin_fixture_deployment(&pool)
		.await
		.unwrap();
	sqlx::query("INSERT INTO registry (tenant,id,version,kind,metadata) VALUES ('acme','aidash.compaction-decider','1.0.0','decider',$1)")
		.bind(&decider).execute(&mut *tx).await.unwrap();
	tx.commit().await.unwrap();
	fixture
		.migrate_before_goals(REGISTRY_PRUNING_MIGRATIONS)
		.await;
	let mut tx = aidash_server::database::scope::begin_fixture_deployment(&pool)
		.await
		.unwrap();
	let stored: serde_json::Value = sqlx::query_scalar("SELECT metadata FROM registry WHERE tenant='acme' AND id='aidash.compaction-decider' AND version='1.0.0'")
		.fetch_one(&mut *tx).await.unwrap();
	assert_eq!(stored, decider);
	let validated: bool = sqlx::query_scalar("SELECT convalidated FROM pg_constraint WHERE conrelid = 'public.registry'::regclass AND conname = 'registry_no_compaction_decider'")
		.fetch_one(&mut *tx).await.unwrap();
	assert!(
		!validated,
		"legacy declarations must not be validated during the upgrade"
	);
	let mut new_decider = decider.clone();
	new_decider["id"] = json!("new-compaction");
	let error = sqlx::query("INSERT INTO registry (tenant,id,version,kind,metadata) VALUES ('acme','new-compaction','1.0.0','decider',$1)")
		.bind(&new_decider).execute(&mut *tx).await.unwrap_err();
	assert_eq!(
		error
			.as_database_error()
			.and_then(|error| error.constraint()),
		Some("registry_no_compaction_decider")
	);
	tx.rollback().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn agent_default_removals_agree_with_rust(#[future] fresh_database: MigrationFixture) {
	let fixture = fresh_database.await;
	fixture.migrate().await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	// registry/0136 rewrote every stored removal of a retired memory tool. Rust
	// refuses a new one; the database alone still admits the old name (#1981).
	for (removals, expected, stored) in [
		(json!(["connection_request"]), true, true),
		(json!(["connection_request", "memory_lookup"]), true, true),
		(json!(["connection_request", "memory_recall"]), false, true),
		(
			json!(["connection_request", "connection_request"]),
			false,
			false,
		),
		(json!(["compaction"]), false, false),
		(json!(["unknown"]), false, false),
	] {
		let config = json!({"model":{"id":"model","version":"1.0.0"},"instructions":"Work","remove_default":removals});
		let rust = serde_json::from_value::<aidash_domain::registry::bindings::AgentBindings>(
			config.clone(),
		)
		.unwrap()
		.validate()
		.is_ok();
		assert_eq!(rust, expected, "Rust: {config}");
		assert_eq!(
			contract_accepts(
				&pool,
				"aidash_agent_bindings_is_valid",
				vec![config.clone()]
			)
			.await,
			stored,
			"SQL: {config}"
		);
	}
}

#[rstest]
#[tokio::test]
async fn native_context_policy_sql_matches_rust(#[future] fresh_database: MigrationFixture) {
	let fixture = fresh_database.await;
	fixture.migrate().await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	for policy in [
		json!({"version":"context-recovery/1"}),
		json!({"version":"context-recovery/1","offload_target":0.7,"protected_tail_fraction":0.25,"reread_immunity_steps":3,"reread_summary_threshold":3,"summary":{"max_tokens":512}}),
		json!({"version":"context-recovery/1","offload_target":0.99}),
		json!({"version":"context-recovery/1","reread_summary_threshold":1}),
		json!({"version":"context-recovery/1","summary":{"model":{"id":"model","version":"1.0.0"}}}),
	] {
		let config = json!({"model":{"id":"model","version":"1.0.0"},"instructions":"Work","context_policy":policy});
		let rust = serde_json::from_value::<aidash_domain::registry::bindings::AgentBindings>(
			config.clone(),
		)
		.is_ok_and(|value| value.validate().is_ok());
		let sql = contract_accepts(
			&pool,
			"aidash_agent_bindings_is_valid",
			vec![config.clone()],
		)
		.await;
		assert_eq!(rust, sql, "{config}");
	}
}

/// Values the database admits and Rust refuses, as `(field, value, Issue)`. The
/// migration that resolves the Issue deletes the entry; a stale one fails.
const ADMITTED_ONLY_BY_SQL: &[(&str, &str, u32)] = &[("exposure", "legacy@1", 2137)];

/// Every word the validators starting with `prefix` mention, so a value only
/// the database knows is judged as well.
async fn validator_words(pool: &PgPool, prefix: &str) -> BTreeSet<String> {
	let query = Query::select()
		.column("prosrc")
		.from(Alias::new("pg_proc"))
		.and_where(Expr::col("proname").like(format!("{prefix}%")))
		.to_string(PostgresQueryBuilder);
	let sources: Vec<String> = sqlx::query_scalar(&query).fetch_all(pool).await.unwrap();
	assert!(!sources.is_empty(), "no validator starts with {prefix}");
	sources
		.iter()
		.flat_map(|source| {
			source.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '@')))
		})
		.filter(|word| word.starts_with(|c: char| c.is_ascii_alphabetic()))
		.map(str::to_owned)
		.collect()
}

/// Every string a JSON Schema allows by name.
fn schema_words(schema: &Value, words: &mut BTreeSet<String>) {
	match schema {
		Value::Object(object) => {
			for (key, value) in object {
				match (key.as_str(), value) {
					("const", Value::String(word)) => {
						words.insert(word.clone());
					}
					("enum", Value::Array(allowed)) => {
						words.extend(allowed.iter().filter_map(Value::as_str).map(str::to_owned));
					}
					_ => schema_words(value, words),
				}
			}
		}
		Value::Array(items) => items.iter().for_each(|item| schema_words(item, words)),
		_ => {}
	}
}

/// The database and Rust admit the same stored values of every versioned policy,
/// omission and `null` included. The database judges what registration wrote, so
/// the Rust side is the check on a stored Source, not on a submitted one.
#[rstest]
#[tokio::test]
async fn policy_versions_admitted_by_sql_match_rust(#[future] fresh_database: MigrationFixture) {
	use aidash_domain::{
		context::source::SourceDeclaration,
		registry::{
			bindings::AgentBindings,
			fields::{AGENT_REGISTRATION, OnRegister, SOURCE_REGISTRATION},
		},
	};
	// Arrange
	let fixture = fresh_database.await;
	fixture.migrate().await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let agent = json!({"model":{"id":"model","version":"1.0.0"},"instructions":"Work"});
	let source = json!({"provider":"aidash.native-context/1","operation":"workspace_retrieval","tools":{"read":[],"write":[],"detail":null},"query":"accepted-inputs-first@1"});
	let agent_schema = serde_json::to_value(schemars::schema_for!(AgentBindings)).unwrap();
	let source_schema = serde_json::to_value(schemars::schema_for!(SourceDeclaration)).unwrap();
	let policies = |table: &'static [(&'static str, OnRegister)]| {
		table
			.iter()
			// `model` is resolved from the catalog; it is not a policy.
			.filter(|(field, class)| !matches!(class, OnRegister::Authored) && *field != "model")
			.map(|(field, _)| *field)
	};

	// Act
	let mut differences = BTreeSet::new();
	for (validator, prefix, minimal, schema, fields) in [
		(
			"aidash_agent_bindings_is_valid",
			"aidash_agent_",
			&agent,
			&agent_schema,
			policies(AGENT_REGISTRATION),
		),
		(
			"aidash_source_declaration_is_valid",
			"aidash_source_declaration_",
			&source,
			&source_schema,
			policies(SOURCE_REGISTRATION),
		),
	] {
		let is_agent = validator == "aidash_agent_bindings_is_valid";
		let mut words = validator_words(&pool, prefix).await;
		schema_words(schema, &mut words);
		words.insert("unknown@99".into());
		for field in fields {
			let mut admitted = 0;
			let candidates = words.iter().map(|word| (word.as_str(), Some(json!(word))));
			for (word, value) in candidates.chain([("null", Some(Value::Null)), ("omitted", None)])
			{
				let mut config = minimal.clone();
				match value {
					None => {
						config.as_object_mut().unwrap().remove(field);
					}
					// Exposure names its version beside its budgets.
					Some(value) if field == "exposure" && !value.is_null() => {
						config[field] = json!({ "version": value });
					}
					Some(value) => config[field] = value,
				}
				let (rust, arguments) = if is_agent {
					(
						serde_json::from_value::<AgentBindings>(config.clone())
							.is_ok_and(|agent| agent.validate().is_ok()),
						vec![config],
					)
				} else {
					(
						serde_json::from_value::<SourceDeclaration>(config.clone())
							.is_ok_and(|source| source.validate_admitted().is_ok()),
						vec![config, json!("workspace_retrieval")],
					)
				};
				let sql = contract_accepts(&pool, validator, arguments).await;
				if rust != sql {
					differences.insert((field, word.to_owned(), sql));
				}
				// Agreement alone would also hold if both read these as a policy.
				if field == "query" && matches!(word, "null" | "omitted") {
					assert!(
						!rust && !sql,
						"a stored Source with {word} {field} was admitted"
					);
				}
				admitted += usize::from(rust);
			}
			assert!(admitted > 0, "no value of {field} was admitted");
		}
	}

	// Assert
	let expected: BTreeSet<_> = ADMITTED_ONLY_BY_SQL
		.iter()
		.map(|(field, value, _)| (*field, (*value).to_owned(), true))
		.collect();
	assert_eq!(
		differences, expected,
		"(field, value, admitted by SQL): add a Registry migration with every policy change"
	);
}

/// No definition is stored, so registration applies every default.
struct NoDefinitions;
#[async_trait::async_trait]
impl aidash_application::ports::registry::DefinitionLookup for NoDefinitions {
	async fn definition(
		&mut self,
		id: &str,
		_: &str,
	) -> aidash_application::Result<aidash_domain::registry::Entry> {
		Err(aidash_application::Error::NotFound(id.into()))
	}
}

/// The Model's constraints judge the row, not a function, so this evaluates the
/// stored CHECK expressions on what registration writes for every value,
/// omission and `null` included.
#[rstest]
#[tokio::test]
async fn model_policies_admitted_by_sql_match_rust(#[future] fresh_database: MigrationFixture) {
	use aidash_domain::{
		model::ModelConfig,
		registry::{
			Entry,
			fields::{MODEL_REGISTRATION, OnRegister},
		},
	};
	// Arrange
	let fixture = fresh_database.await;
	fixture.migrate().await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let mut checks = vec![];
	for name in [
		"registry_model_config",
		"registry_model_cache_mode",
		"registry_model_wire_api",
	] {
		let definition = constraint_definition(&pool, name).await;
		let expression = definition.strip_prefix("CHECK ").expect(name);
		// A CHECK that evaluates to NULL admits the row.
		checks.push(format!("COALESCE({expression}, true)"));
	}
	let admits = format!(
		"SELECT {} FROM (SELECT 'model'::text AS kind, $1::jsonb AS metadata) AS registry",
		checks.join(" AND ")
	);
	let mut words = BTreeSet::from(["unknown@99".to_owned()]);
	schema_words(
		&serde_json::to_value(schemars::schema_for!(ModelConfig)).unwrap(),
		&mut words,
	);

	// Act
	let mut differences = vec![];
	for (model_id, words) in [
		("anthropic/claude-haiku-5.5", words),
		// Registration derives no Cache Mode here, and only Rust knows which
		// slugs accept a named one.
		("google/gemini-3.8-flash", BTreeSet::new()),
	] {
		for (field, _) in MODEL_REGISTRATION
			.iter()
			.filter(|(_, class)| !matches!(class, OnRegister::Authored))
		{
			let mut admitted = 0;
			for value in words
				.iter()
				.map(|word| Some(json!(word)))
				.chain([None, Some(Value::Null)])
			{
				let mut entry: Entry = serde_json::from_value(json!({"id":"model","version":"1.0.0","kind":"model","name":{"en":"Model"},"description":{"en":"Fixture"},"config":{"provider":"openrouter","provider_credential":"openrouter","model_id":model_id,"endpoint":"https://openrouter.ai/api/v1","context_window":200_000,"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}}})).unwrap();
				if let Some(value) = &value {
					entry.config[*field] = value.clone();
				}
				aidash_application::registry::apply_definition_defaults(
					&mut NoDefinitions,
					&mut entry,
				)
				.await;
				let rust = serde_json::from_value::<ModelConfig>(entry.config.clone()).is_ok_and(
					|model| {
						model.validate_cache_mode().is_ok() && model.validate_wire_api().is_ok()
					},
				);
				let sql: bool = sqlx::query_scalar(&admits)
					.bind(json!({"config": entry.config}))
					.fetch_one(&pool)
					.await
					.unwrap();
				if rust != sql {
					differences.push((model_id, *field, value, sql));
				}
				admitted += usize::from(rust);
			}
			assert!(admitted > 0, "no value of {field} was admitted");
		}
	}

	// Assert
	assert!(
		differences.is_empty(),
		"(model, field, value, admitted by SQL): add a Registry migration with every policy change: {differences:?}"
	);
}

#[rstest]
#[tokio::test]
async fn attachment_tools_migration_admits_and_reverses_the_new_contract(
	#[future] fresh_database: MigrationFixture,
) {
	let fixture = fresh_database.await;
	fixture
		.migrate_before_goals(REGISTRY_PRUNING_MIGRATIONS)
		.await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let descriptor = serde_json::to_value(
		aidash_domain::tool::providers::core_descriptor("aidash://fixture", "attachment_copy")
			.unwrap(),
	)
	.unwrap();
	let agent = json!({"schema_version":1,"model":{"id":"model","version":"1.0.0"},"instructions":"Work", "remove_default":["attachment_copy"]});
	for (function, value) in [
		("aidash_descriptor_is_valid", descriptor.clone()),
		("aidash_agent_bindings_is_valid", agent.clone()),
	] {
		assert!(contract_accepts(&pool, function, vec![value]).await);
	}
	let migration =
		FilesystemSource::new(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"))
			.get_migration("registry", "0056_attachment_tools")
			.await
			.unwrap();
	let mut executor =
		reinhardt::db::migrations::DatabaseMigrationExecutor::new(fixture.connection.clone());
	executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap();
	for (function, value) in [
		("aidash_descriptor_is_valid", descriptor.clone()),
		("aidash_agent_bindings_is_valid", agent.clone()),
	] {
		assert!(!contract_accepts(&pool, function, vec![value]).await);
	}
	executor
		.apply_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap();
	assert!(contract_accepts(&pool, "aidash_descriptor_is_valid", vec![descriptor]).await);
	assert!(contract_accepts(&pool, "aidash_agent_bindings_is_valid", vec![agent]).await);
}

#[rstest]
#[tokio::test]
async fn prompt_cache_migration_admits_new_keys_and_reverses(
	#[future] fresh_database: MigrationFixture,
) {
	use aidash_server::apps::registry::{models::Definition, services::states::DefinitionKind};
	// Arrange
	let fixture = fresh_database.await;
	fixture.migrate_before_tenant_registry().await;
	fixture.tenant_root("acme").await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let agent = |cache: Option<serde_json::Value>| {
		let mut config = json!({"schema_version":1,"model":{"id":"model","version":"1.0.0"},"instructions":"Work","projection_version":"ordered"});
		if let Some(mode) = cache {
			config["prompt_cache"] = mode;
		}
		config
	};
	let model = |id: &str, cache_mode: serde_json::Value| {
		let metadata = json!({"id":id,"version":"1.0.0","kind":"model",
			"name":{"en":"Prompt cache fixture"},"description":{"en":"Migration test"},
			"config":{"provider":"openrouter","model_id":"anthropic/model",
				"endpoint":"http://127.0.0.1:1/v1","context_window":32768,"max_output_tokens":4096,
				"modalities":["text"],"cost":{},
				"projection_versions":["legacy","ordered"],"cache_mode":cache_mode}});
		Definition::build()
			.tenant("acme")
			.id(id)
			.version("1.0.0")
			.kind(DefinitionKind::Model)
			.metadata(metadata.into())
			.finish()
	};
	// Act / Assert: the Agent contract admits prompt_cache off and explicit only.
	for (cache, accepted) in [
		(None, true),
		(Some(json!(null)), true),
		(Some(json!("off")), true),
		(Some(json!("explicit")), true),
		(Some(json!("automatic")), false),
		(Some(json!(true)), false),
	] {
		assert_eq!(
			contract_accepts(
				&pool,
				"aidash_agent_bindings_is_valid",
				vec![agent(cache.clone())]
			)
			.await,
			accepted,
			"{cache:?}"
		);
	}
	// The catalog edit extends the current allowlist, keeping earlier additions.
	let upgraded = constraint_definition(&pool, "registry_model_config").await;
	for key in ["cache_mode", "projection_versions", "provider_credential"] {
		assert!(upgraded.contains(&format!("'{key}'::text")), "{upgraded}");
	}
	assert!(
		upgraded.contains("'projection_versions'::text, 'cache_mode'::text]"),
		"{upgraded}"
	);
	let migrations =
		FilesystemSource::new(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"))
			.all_migrations()
			.await
			.unwrap();
	let migration = migrations
		.into_iter()
		.find(|m| m.app_label == "registry" && m.name == "0018_prompt_cache")
		.unwrap();
	let mut executor =
		reinhardt::db::migrations::DatabaseMigrationExecutor::new(fixture.connection.clone());
	executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap();
	// Assert: the reverse restores the 0017 contracts.
	assert!(
		!contract_accepts(
			&pool,
			"aidash_agent_bindings_is_valid",
			vec![agent(Some(json!("explicit")))]
		)
		.await
	);
	assert!(contract_accepts(&pool, "aidash_agent_bindings_is_valid", vec![agent(None)]).await);
	assert_eq!(
		constraint_definition(&pool, "registry_model_config").await,
		upgraded.replace(", 'cache_mode'::text", "")
	);
	executor
		.apply_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap();
	assert_eq!(
		constraint_definition(&pool, "registry_model_config").await,
		upgraded
	);
	// Act / Assert: the model constraints admit declared cache modes only.
	let lease = DatabaseConnectionLease::register(fixture.connection.clone()).unwrap();
	let mut connection = lease.handle();
	for (id, mode) in [
		("none-model", "none"),
		("automatic-model", "automatic"),
		("explicit-model", "explicit"),
	] {
		Definition::objects()
			.create_with_conn(&mut connection, &model(id, json!(mode)))
			.await
			.unwrap();
	}
	for (id, mode) in [("bad-model", json!("always")), ("typed-model", json!(true))] {
		let error = Definition::objects()
			.create_with_conn(&mut connection, &model(id, mode))
			.await
			.unwrap_err();
		let database = error.database_error().expect("database constraint error");
		assert_eq!(
			database.constraint(),
			Some("registry_model_cache_mode"),
			"{error}"
		);
	}
	// Act / Assert: a stored key refuses the rollback before any DDL runs.
	let error = executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap_err();
	assert!(
		error
			.to_string()
			.contains("registry 0018_prompt_cache cannot be reversed"),
		"{error}"
	);
	assert_eq!(
		constraint_definition(&pool, "registry_model_config").await,
		upgraded
	);
}

#[rstest]
#[tokio::test]
async fn tool_parallelism_migration_reverses_to_deferred_exposure_and_refuses_stored_fields(
	#[future] fresh_database: MigrationFixture,
) {
	use aidash_server::apps::registry::{models::Definition, services::states::DefinitionKind};
	// Arrange
	let fixture = fresh_database.await;
	fixture.migrate_before_tenant_registry().await;
	fixture.tenant_root("acme").await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let agent = |extra: serde_json::Value| {
		let mut config = json!({"schema_version":1,"model":{"id":"model","version":"1.0.0"},"instructions":"Work","projection_version":"ordered","prompt_cache":"explicit"});
		config
			.as_object_mut()
			.unwrap()
			.extend(extra.as_object().unwrap().clone());
		config
	};
	let parallel = json!({"tool_parallelism":2});
	let deferred = json!({"exposure":{"version":"deferred@1"}});
	// The 0021 bodies keep the 0019 deferred exposure contract beside the ceiling.
	assert!(
		contract_accepts(
			&pool,
			"aidash_agent_bindings_is_valid",
			vec![agent(
				json!({"tool_parallelism":2,"exposure":{"version":"deferred@1"}})
			)]
		)
		.await
	);
	let query = Query::select()
		.expr(Expr::cust(
			"pg_get_functiondef('public.guard_installation_config()'::regprocedure)",
		))
		.to_string(PostgresQueryBuilder);
	let upgraded: String = sqlx::query_scalar(&query).fetch_one(&pool).await.unwrap();
	assert!(
		upgraded.contains("'cluster','max_steps','exposure','tool_parallelism']::text[]"),
		"{upgraded}"
	);
	let migrations =
		FilesystemSource::new(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"))
			.all_migrations()
			.await
			.unwrap();
	let migration = migrations
		.into_iter()
		.find(|m| m.app_label == "registry" && m.name == "0021_tool_parallelism")
		.unwrap();
	let mut executor =
		reinhardt::db::migrations::DatabaseMigrationExecutor::new(fixture.connection.clone());
	// Act: reverse with no stored parallelism fields.
	executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap();
	// Assert: the 0019_deferred_exposure Agent contract and guard are restored.
	assert!(
		contract_accepts(
			&pool,
			"aidash_agent_bindings_is_valid",
			vec![agent(deferred)]
		)
		.await
	);
	assert!(
		!contract_accepts(
			&pool,
			"aidash_agent_bindings_is_valid",
			vec![agent(parallel.clone())]
		)
		.await
	);
	let restored: String = sqlx::query_scalar(&query).fetch_one(&pool).await.unwrap();
	assert_eq!(restored, upgraded.replace(",'tool_parallelism'", ""));
	executor
		.apply_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap();
	let reapplied: String = sqlx::query_scalar(&query).fetch_one(&pool).await.unwrap();
	assert_eq!(reapplied, upgraded);
	// Arrange: a registered Agent declaring a Tool Parallelism ceiling.
	let lease = DatabaseConnectionLease::register(fixture.connection.clone()).unwrap();
	let mut connection = lease.handle();
	let model = json!({"id":"model","version":"1.0.0","kind":"model",
		"name":{"en":"Parallel fixture"},"description":{"en":"Migration test"},
		"config":{"provider":"openrouter","model_id":"anthropic/model",
			"endpoint":"http://127.0.0.1:1/v1","context_window":32768,"max_output_tokens":4096,
			"modalities":["text"],"cost":{}}});
	Definition::objects()
		.create_with_conn(
			&mut connection,
			&Definition::build()
				.tenant("acme")
				.id("model")
				.version("1.0.0")
				.kind(DefinitionKind::Model)
				.metadata(model.into())
				.finish(),
		)
		.await
		.unwrap();
	// A missing optional restriction on an earlier Binding must not hide a
	// later concurrency declaration. No Tool Parallelism ceiling is present,
	// so these rollbacks exercise the nested restriction guard itself.
	for concurrency in [None, Some("sequential"), Some("shared_read")] {
		let id = format!("binding-{}", concurrency.unwrap_or("unrestricted"));
		let target = |id: &str| json!({"registry_deployment":"aidash://migration","id":id,"version":"1.0.0"});
		let mut config = agent(json!({"bindings":[
			{"kind":"tool","target":target("first"),"alias":"first"},
			{"kind":"tool","target":target("second"),"alias":"second","narrow":{}},
			{"kind":"tool","target":target("third"),"alias":"third"}
		]}));
		if let Some(concurrency) = concurrency {
			config["bindings"][2]["narrow"] = json!({"concurrency":concurrency});
		}
		let metadata = json!({"id":id,"version":"1.0.0","kind":"agent",
			"name":{"en":"Binding guard"},"description":{"en":"Migration test"},
			"config":config});
		Definition::objects()
			.create_with_conn(
				&mut connection,
				&Definition::build()
					.tenant("acme")
					.id(id.clone())
					.version("1.0.0")
					.kind(DefinitionKind::Agent)
					.metadata(metadata.into())
					.finish(),
			)
			.await
			.unwrap();
		let result = executor
			.rollback_migrations(std::slice::from_ref(&migration))
			.await;
		if concurrency.is_some() {
			let error = result.unwrap_err();
			assert!(
				error.to_string().contains(
					"definitions, packages or installations declare tool_parallelism or narrow.concurrency"
				),
				"{error}"
			);
			assert!(
				contract_accepts(
					&pool,
					"aidash_agent_bindings_is_valid",
					vec![agent(parallel.clone())]
				)
				.await,
				"the denied rollback must retain the upgraded contract"
			);
		} else {
			result.unwrap();
			executor
				.apply_migrations(std::slice::from_ref(&migration))
				.await
				.unwrap();
		}
		Definition::objects()
			.filter(Definition::field_id().eq(id))
			.delete_with_conn(&mut connection)
			.await
			.unwrap();
	}

	let metadata = json!({"id":"parallel","version":"1.0.0","kind":"agent",
		"name":{"en":"Parallel"},"description":{"en":"Migration test"},"config":agent(parallel.clone())});
	Definition::objects()
		.create_with_conn(
			&mut connection,
			&Definition::build()
				.tenant("acme")
				.id("parallel")
				.version("1.0.0")
				.kind(DefinitionKind::Agent)
				.metadata(metadata.into())
				.finish(),
		)
		.await
		.unwrap();
	// Act / Assert: the stored field refuses the rollback before any DDL runs.
	let error = executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap_err();
	assert!(
		error
			.to_string()
			.contains("registry 0021_tool_parallelism cannot be reversed"),
		"{error}"
	);
	assert!(
		contract_accepts(
			&pool,
			"aidash_agent_bindings_is_valid",
			vec![agent(parallel)]
		)
		.await
	);
}

#[rstest]
#[tokio::test]
async fn context_policy_migration_validates_policies_and_refuses_rollback_while_stored(
	#[future] fresh_database: MigrationFixture,
) {
	use aidash_server::apps::registry::{models::Definition, services::states::DefinitionKind};
	// Arrange
	let fixture = fresh_database.await;
	fixture.migrate_before_tenant_registry().await;
	fixture.tenant_root("acme").await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let agent = |policy: serde_json::Value| {
		json!({"schema_version":1,"model":{"id":"model","version":"1.0.0"},"instructions":"Work",
			"tool_parallelism":2,"exposure":{"version":"deferred@1"},"context_policy":policy})
	};
	let summarized = json!({"version":"context-recovery/1","preserve_recent":8,
		"overflow_retries":4,"overflow_shrink":0.5,
		"summary":{"model":{"id":"model","version":"1.0.0"},"max_tokens":256,"call_budget":64}});
	// Assert: the contract mirrors ContextPolicy::validate, beside the 0021 keys.
	for valid in [
		summarized.clone(),
		json!({"version":"context-recovery/1"}),
		json!({"version":"context-recovery/1","overflow_retries":0,"overflow_shrink":0.9,"summary":null}),
		json!(null),
	] {
		assert!(
			contract_accepts(
				&pool,
				"aidash_agent_bindings_is_valid",
				vec![agent(valid.clone())]
			)
			.await,
			"{valid}"
		);
	}
	let summary = |field: serde_json::Value| {
		let mut policy = summarized.clone();
		policy["summary"]
			.as_object_mut()
			.unwrap()
			.extend(field.as_object().unwrap().clone());
		policy
	};
	for invalid in [
		json!("context-recovery/1"),
		json!({"version":"context-recovery/2"}),
		json!({"preserve_recent":8}),
		json!({"version":"context-recovery/1","unknown":true}),
		json!({"version":"context-recovery/1","preserve_recent":5}),
		json!({"version":"context-recovery/1","preserve_recent":1001}),
		json!({"version":"context-recovery/1","preserve_recent":6.5}),
		json!({"version":"context-recovery/1","preserve_recent":null}),
		json!({"version":"context-recovery/1","overflow_retries":5}),
		json!({"version":"context-recovery/1","overflow_shrink":0.95}),
		json!({"version":"context-recovery/1","overflow_shrink":0.4}),
		json!({"version":"context-recovery/1","overflow_shrink":"0.75"}),
		json!({"version":"context-recovery/1","summary":{"max_tokens":256}}),
		summary(json!({"max_tokens":255})),
		summary(json!({"max_tokens":4097})),
		summary(json!({"call_budget":0})),
		summary(json!({"call_budget":65})),
		summary(json!({"model":{"id":"","version":"1.0.0"}})),
		summary(json!({"fallback":true})),
	] {
		assert!(
			!contract_accepts(
				&pool,
				"aidash_agent_bindings_is_valid",
				vec![agent(invalid.clone())]
			)
			.await,
			"{invalid}"
		);
	}
	let migration =
		FilesystemSource::new(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"))
			.all_migrations()
			.await
			.unwrap()
			.into_iter()
			.find(|m| m.app_label == "registry" && m.name == "0022_context_policy")
			.unwrap();
	let mut executor =
		reinhardt::db::migrations::DatabaseMigrationExecutor::new(fixture.connection.clone());
	// Act / Assert: without stored policies the reverse restores the 0021 contract.
	executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap();
	let mut plain = agent(json!(null));
	plain.as_object_mut().unwrap().remove("context_policy");
	assert!(contract_accepts(&pool, "aidash_agent_bindings_is_valid", vec![plain]).await);
	assert!(
		!contract_accepts(
			&pool,
			"aidash_agent_bindings_is_valid",
			vec![agent(summarized.clone())]
		)
		.await
	);
	executor
		.apply_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap();
	// Arrange: the registry write path admits a valid policy and rejects an invalid one.
	let lease = DatabaseConnectionLease::register(fixture.connection.clone()).unwrap();
	let mut connection = lease.handle();
	let model = json!({"id":"model","version":"1.0.0","kind":"model",
		"name":{"en":"Context fixture"},"description":{"en":"Migration test"},
		"config":{"provider":"openrouter","model_id":"anthropic/model",
			"endpoint":"http://127.0.0.1:1/v1","context_window":32768,"max_output_tokens":4096,
			"modalities":["text"],"cost":{}}});
	Definition::objects()
		.create_with_conn(
			&mut connection,
			&Definition::build()
				.tenant("acme")
				.id("model")
				.version("1.0.0")
				.kind(DefinitionKind::Model)
				.metadata(model.into())
				.finish(),
		)
		.await
		.unwrap();
	let definition = |id: &str, policy: serde_json::Value| {
		Definition::build()
			.tenant("acme")
			.id(id)
			.version("1.0.0")
			.kind(DefinitionKind::Agent)
			.metadata(
				json!({"id":id,"version":"1.0.0","kind":"agent",
					"name":{"en":"Context policy"},"description":{"en":"Migration test"},
					"config":agent(policy)})
				.into(),
			)
			.finish()
	};
	assert!(
		Definition::objects()
			.create_with_conn(
				&mut connection,
				&definition(
					"unbounded",
					json!({"version":"context-recovery/1","overflow_retries":5})
				),
			)
			.await
			.is_err(),
		"the database contract must reject an invalid Context Policy"
	);
	Definition::objects()
		.create_with_conn(
			&mut connection,
			&definition("recovering", summarized.clone()),
		)
		.await
		.unwrap();
	// Act / Assert: the stored policy refuses the rollback before any DDL runs.
	let error = executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap_err();
	assert!(
		error.to_string().contains(
			"registry 0022_context_policy cannot be reversed: definitions, packages or installations declare context_policy"
		),
		"{error}"
	);
	assert!(
		contract_accepts(
			&pool,
			"aidash_agent_bindings_is_valid",
			vec![agent(summarized)]
		)
		.await,
		"the denied rollback must retain the upgraded contract"
	);
}

#[rstest]
#[tokio::test]
async fn completion_policy_migration_validates_policies_and_refuses_rollback_while_stored(
	#[future] fresh_database: MigrationFixture,
) {
	use aidash_server::apps::registry::{models::Definition, services::states::DefinitionKind};
	// Arrange
	let fixture = fresh_database.await;
	fixture
		.migrate_before_goals(REGISTRY_PRUNING_MIGRATIONS)
		.await;
	fixture.tenant_root("acme").await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let agent = |policy: serde_json::Value| {
		json!({"schema_version":1,"model":{"id":"model","version":"1.0.0"},"instructions":"Work",
			"context_policy":{"version":"context-recovery/1"},"completion":policy})
	};
	let check = |field: serde_json::Value| {
		let mut check = json!({"name":"tests","capability":"shell","command":"cargo test"});
		check
			.as_object_mut()
			.unwrap()
			.extend(field.as_object().unwrap().clone());
		json!({"version":"checks/1","checks":[check]})
	};
	let full = json!({"version":"checks/1","repair_allowance":16,"verification_seconds":3600,
		"exception":true,"checks":[
			{"name":"build","capability":"shell","command":"make","timeout_seconds":600,"when":"always"},
			{"name":"unit-tests_2","capability":"shell","command":"make test","timeout_seconds":null,"when":"content_changed"}]});
	let many_checks = json!({"version":"checks/1","repair_allowance":17,
		"checks":(0..9).map(|index| json!({
			"name":format!("check-{index}"),"capability":"shell","command":"make test"
		})).collect::<Vec<_>>()});
	// Assert: the contract mirrors CompletionPolicy::validate beside the 0022 keys.
	for valid in [full.clone(), many_checks, check(json!({})), json!(null)] {
		assert!(
			contract_accepts(
				&pool,
				"aidash_agent_bindings_is_valid",
				vec![agent(valid.clone())]
			)
			.await,
			"{valid}"
		);
	}
	for invalid in [
		json!("checks/1"),
		json!({"version":"checks/2","checks":[{"name":"t","capability":"shell","command":"x"}]}),
		json!({"version":"checks/1","checks":[]}),
		json!({"version":"checks/1","checks":[{"name":"t","capability":"shell","command":"x"}],"repair_allowance":4294967296_u64}),
		json!({"version":"checks/1","checks":[{"name":"t","capability":"shell","command":"x"}],"verification_seconds":0}),
		json!({"version":"checks/1","checks":[{"name":"t","capability":"shell","command":"x"}],"exception":"yes"}),
		// CompletionPolicy has no Option for these, so an explicit null is not
		// an omission.
		json!({"version":"checks/1","checks":[{"name":"t","capability":"shell","command":"x"}],"repair_allowance":null}),
		json!({"version":"checks/1","checks":[{"name":"t","capability":"shell","command":"x"}],"verification_seconds":null}),
		json!({"version":"checks/1","checks":[{"name":"t","capability":"shell","command":"x"}],"exception":null}),
		json!({"version":"checks/1","checks":null}),
		json!({"version":"checks/1","checks":[{"name":"t","capability":"shell","command":"x"}],"unknown":true}),
		json!({"version":"checks/1","checks":[{"name":"t","capability":"shell","command":"x"},{"name":"t","capability":"shell","command":"y"}]}),
		check(json!({"capability":"code_interpreter"})),
		check(json!({"name":"Tests"})),
		check(json!({"name":"-tests"})),
		check(json!({"command":"  "})),
		// Blank to Rust's `trim`, not just to one-argument `btrim`.
		check(json!({"command":"\t\n\u{3000}"})),
		check(json!({"command":"x".repeat(65_537)})),
		check(json!({"timeout_seconds":0})),
		check(json!({"timeout_seconds":601})),
		check(json!({"when":"sometimes"})),
		check(json!({"when":null})),
		check(json!({"arguments":"chosen by the model"})),
	] {
		assert!(
			!contract_accepts(
				&pool,
				"aidash_agent_bindings_is_valid",
				vec![agent(invalid.clone())]
			)
			.await,
			"{invalid}"
		);
	}
	let migration =
		FilesystemSource::new(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"))
			.all_migrations()
			.await
			.unwrap()
			.into_iter()
			.find(|m| m.app_label == "registry" && m.name == "0029_completion_policy")
			.unwrap();
	let mut executor =
		reinhardt::db::migrations::DatabaseMigrationExecutor::new(fixture.connection.clone());
	// Act / Assert: without stored policies the reverse restores the 0022 contract.
	executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap();
	let mut plain = agent(json!(null));
	plain.as_object_mut().unwrap().remove("completion");
	assert!(contract_accepts(&pool, "aidash_agent_bindings_is_valid", vec![plain]).await);
	assert!(
		!contract_accepts(
			&pool,
			"aidash_agent_bindings_is_valid",
			vec![agent(full.clone())]
		)
		.await
	);
	executor
		.apply_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap();
	// Arrange: the registry write path stores a valid policy.
	let lease = DatabaseConnectionLease::register(fixture.connection.clone()).unwrap();
	let mut connection = lease.handle();
	let model = json!({"id":"model","version":"1.0.0","kind":"model",
		"name":{"en":"Completion fixture"},"description":{"en":"Migration test"},
		"config":{"provider":"openrouter","model_id":"anthropic/model",
			"endpoint":"http://127.0.0.1:1/v1","context_window":32768,"max_output_tokens":4096,
			"modalities":["text"],"cost":{}}});
	Definition::objects()
		.create_with_conn(
			&mut connection,
			&Definition::build()
				.tenant("acme")
				.id("model")
				.version("1.0.0")
				.kind(DefinitionKind::Model)
				.metadata(model.into())
				.finish(),
		)
		.await
		.unwrap();
	Definition::objects()
		.create_with_conn(
			&mut connection,
			&Definition::build()
				.tenant("acme")
				.id("verified")
				.version("1.0.0")
				.kind(DefinitionKind::Agent)
				.metadata(
					json!({"id":"verified","version":"1.0.0","kind":"agent",
						"name":{"en":"Completion policy"},"description":{"en":"Migration test"},
						"config":agent(full.clone())})
					.into(),
				)
				.finish(),
		)
		.await
		.unwrap();
	// Act / Assert: the stored policy refuses the rollback before any DDL runs.
	let error = executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap_err();
	assert!(
		error.to_string().contains(
			"registry 0029_completion_policy cannot be reversed: Agent definitions declare completion"
		),
		"{error}"
	);
	assert!(
		contract_accepts(&pool, "aidash_agent_bindings_is_valid", vec![agent(full)]).await,
		"the denied rollback must retain the upgraded contract"
	);
}

#[rstest]
#[tokio::test]
async fn agent_plugins_migration_validates_references_and_refuses_rollback_while_stored(
	#[future] fresh_database: MigrationFixture,
) {
	use aidash_server::apps::registry::{models::Definition, services::states::DefinitionKind};
	// Arrange
	let fixture = fresh_database.await;
	fixture
		.migrate_before_goals(REGISTRY_PRUNING_MIGRATIONS)
		.await;
	fixture.tenant_root("acme").await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let digest = format!("sha256:{}", "ab01".repeat(16));
	let plugin = |field: serde_json::Value| {
		let mut plugin = json!({"digest":digest,"name":"tools","source":"https://github.com/acme/tools/tree/0123456789abcdef0123456789abcdef01234567",
			"skills":["review"],"servers":{},"findings":[]});
		plugin
			.as_object_mut()
			.unwrap()
			.extend(field.as_object().unwrap().clone());
		plugin
	};
	let agent = |instructions: &str, plugins: serde_json::Value| {
		json!({"schema_version":1,"model":{"id":"model","version":"1.0.0"},"instructions":instructions,
			"agent_plugins":plugins})
	};
	// Assert: the contract mirrors AgentBindings::validate_agent_plugins' shape.
	for valid in [
		json!([]),
		json!([plugin(json!({}))]),
		json!([plugin(json!({"version":"1.2.0","license":"MIT"}))]),
		json!(
			(0..9)
				.map(|n| plugin(json!({"name":format!("tools-{n}")})))
				.collect::<Vec<_>>()
		),
	] {
		assert!(
			contract_accepts(
				&pool,
				"aidash_agent_bindings_is_valid",
				vec![agent("Work", valid.clone())]
			)
			.await,
			"{valid}"
		);
	}
	for invalid in [
		json!(null),
		json!("plugins"),
		json!({"digest":digest}),
		json!([null]),
		json!([plugin(json!({"digest":"sha256:ABCD"}))]),
		json!([plugin(
			json!({"digest":format!("sha256:{}", "ab".repeat(31))})
		)]),
		json!([plugin(
			json!({"digest":format!("sha256:{}", "AB".repeat(32))})
		)]),
		json!([plugin(json!({"digest":7}))]),
		json!([plugin(json!({"name":7}))]),
		json!([plugin(json!({"source":null}))]),
		json!([plugin(json!({"skills":{}}))]),
		json!([plugin(json!({"findings":"none"}))]),
		json!([plugin(json!({"servers":[]}))]),
	] {
		assert!(
			!contract_accepts(
				&pool,
				"aidash_agent_bindings_is_valid",
				vec![agent("Work", invalid.clone())]
			)
			.await,
			"{invalid}"
		);
	}
	// Assert: a plugin with Skills stands in for instructions, one without does not.
	assert!(
		contract_accepts(
			&pool,
			"aidash_agent_bindings_is_valid",
			vec![agent("", json!([plugin(json!({}))]))]
		)
		.await
	);
	assert!(
		!contract_accepts(
			&pool,
			"aidash_agent_bindings_is_valid",
			vec![agent("", json!([plugin(json!({"skills":[]}))]))]
		)
		.await
	);
	assert!(
		!contract_accepts(
			&pool,
			"aidash_agent_bindings_is_valid",
			vec![agent("", json!([]))]
		)
		.await
	);
	let migration =
		FilesystemSource::new(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"))
			.all_migrations()
			.await
			.unwrap()
			.into_iter()
			.find(|m| m.app_label == "registry" && m.name == "0041_agent_plugins_definition")
			.unwrap();
	let mut executor =
		reinhardt::db::migrations::DatabaseMigrationExecutor::new(fixture.connection.clone());
	// Act / Assert: without stored references the reverse restores the 0029 contract.
	executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap();
	assert!(
		contract_accepts(
			&pool,
			"aidash_agent_bindings_is_valid",
			vec![
				json!({"schema_version":1,"model":{"id":"model","version":"1.0.0"},"instructions":"Work"})
			]
		)
		.await
	);
	assert!(
		!contract_accepts(
			&pool,
			"aidash_agent_bindings_is_valid",
			vec![agent("Work", json!([plugin(json!({}))]))]
		)
		.await
	);
	executor
		.apply_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap();
	// Arrange: the registry write path stores a valid reference.
	let lease = DatabaseConnectionLease::register(fixture.connection.clone()).unwrap();
	let mut connection = lease.handle();
	let model = json!({"id":"model","version":"1.0.0","kind":"model",
		"name":{"en":"Plugin fixture"},"description":{"en":"Migration test"},
		"config":{"provider":"openrouter","model_id":"anthropic/model",
			"endpoint":"http://127.0.0.1:1/v1","context_window":32768,"max_output_tokens":4096,
			"modalities":["text"],"cost":{}}});
	Definition::objects()
		.create_with_conn(
			&mut connection,
			&Definition::build()
				.tenant("acme")
				.id("model")
				.version("1.0.0")
				.kind(DefinitionKind::Model)
				.metadata(model.into())
				.finish(),
		)
		.await
		.unwrap();
	let referenced = agent("", json!([plugin(json!({}))]));
	Definition::objects()
		.create_with_conn(
			&mut connection,
			&Definition::build()
				.tenant("acme")
				.id("tooled")
				.version("1.0.0")
				.kind(DefinitionKind::Agent)
				.metadata(
					json!({"id":"tooled","version":"1.0.0","kind":"agent",
						"name":{"en":"Plugin agent"},"description":{"en":"Migration test"},
						"config":referenced.clone()})
					.into(),
				)
				.finish(),
		)
		.await
		.unwrap();
	// Act / Assert: the stored reference refuses the rollback before any DDL runs.
	let error = executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap_err();
	assert!(
		error.to_string().contains(
			"registry 0041_agent_plugins_definition cannot be reversed: Agent definitions declare agent_plugins"
		),
		"{error}"
	);
	assert!(
		contract_accepts(&pool, "aidash_agent_bindings_is_valid", vec![referenced]).await,
		"the denied rollback must retain the upgraded contract"
	);
}

#[rstest]
#[tokio::test]
async fn agent_plugin_settings_migration_validates_the_key_and_refuses_rollback_while_stored(
	#[future] fresh_database: MigrationFixture,
) {
	use aidash_server::apps::registry::{models::Definition, services::states::DefinitionKind};
	// Arrange
	let fixture = fresh_database.await;
	fixture
		.migrate_before_goals(REGISTRY_PRUNING_MIGRATIONS)
		.await;
	fixture.tenant_root("acme").await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let agent = |settings: serde_json::Value| {
		json!({"schema_version":1,"model":{"id":"model","version":"1.0.0"},"instructions":"Work",
			"agent_plugin_settings":settings})
	};
	let digest = format!("sha256:{}", "ab01".repeat(16));
	// The current validator must accept both independently versioned contracts.
	for version in ["legacy@1", "structured@3", "structured@4"] {
		let mut combined = agent(json!({"acme":{"docs":{"tools":["search"]}}}));
		combined["projection_version"] = json!("native");
		combined["harness_contract"] = json!(version);
		assert!(
			contract_accepts(
				&pool,
				"aidash_agent_bindings_is_valid",
				vec![combined.clone()]
			)
			.await,
			"Harness Contract and Agent Plugin settings must coexist: {version}"
		);
		combined["harness_contract"] = json!("structured@99");
		assert!(!contract_accepts(&pool, "aidash_agent_bindings_is_valid", vec![combined]).await);
	}
	// The compaction rebuild (#850) retired the implicit compaction default.
	// Agent Plugin settings must not bring back a removal of it, with or
	// without a Decider Binding.
	let mut compaction = json!({"schema_version":1,"model":{"id":"model","version":"1.0.0"},
		"instructions":"Work","remove_default":["compaction"]});
	let mut deferred_compaction = compaction.clone();
	deferred_compaction["exposure"] = json!({"version":"deferred@1"});
	compaction["bindings"] = json!([{"kind":"decider",
		"target":{"registry_deployment":"aidash://local","id":"decider","version":"1.0.0"},
		"narrow":{"decision":{"threshold":"3fd0000000000000","preserve_recent":8,
			"forbid_apply":true,"max_calls_per_run":2}}}]);
	let compaction_agents = [deferred_compaction, compaction];
	for config in &compaction_agents {
		let mut with_settings = config.clone();
		with_settings["agent_plugin_settings"] = json!({"acme":{"docs":{"tools":["search"]}}});
		assert!(
			!contract_accepts(&pool, "aidash_agent_bindings_is_valid", vec![with_settings]).await,
			"Agent Plugin settings must not revive the compaction default: {config}"
		);
	}
	// Assert: the contract mirrors PluginSettings' shape: plugin to server to settings.
	for valid in [
		json!({}),
		json!({"acme":{}}),
		json!({"acme":{"docs":{}}}),
		json!({"acme":{"docs":{"tools":["search","fetch"]}}}),
		json!({"acme":{"docs":{"tools":[]}}}),
		json!({"acme":{"docs":{"tools":null,"exposure":null}}}),
		json!({"acme":{"docs":{"exposure":"eager"},"wiki":{"exposure":"deferred"}}}),
		json!({"acme":{"docs":{"read_only":[]}}}),
		json!({"acme":{"docs":{"tools":["search"],"exposure":"eager",
			"read_only":[{"name":"search","schema_digest":digest}]}}}),
		json!({"acme":{"docs":{}},"globex":{"api":{"exposure":"eager"}}}),
	] {
		assert!(
			contract_accepts(
				&pool,
				"aidash_agent_bindings_is_valid",
				vec![agent(valid.clone())]
			)
			.await,
			"{valid}"
		);
	}
	for invalid in [
		json!(null),
		json!([]),
		json!("settings"),
		json!({"acme":null}),
		json!({"acme":[]}),
		json!({"acme":"docs"}),
		json!({"acme":{"docs":null}}),
		json!({"acme":{"docs":[]}}),
		json!({"acme":{"docs":{"tool":["search"]}}}),
		json!({"acme":{"docs":{"tools":"search"}}}),
		json!({"acme":{"docs":{"tools":{}}}}),
		json!({"acme":{"docs":{"tools":[1]}}}),
		json!({"acme":{"docs":{"exposure":{"mode":"eager"}}}}),
		json!({"acme":{"docs":{"exposure":"lazy"}}}),
		json!({"acme":{"docs":{"exposure":true}}}),
		json!({"acme":{"docs":{"read_only":null}}}),
		json!({"acme":{"docs":{"read_only":{}}}}),
		json!({"acme":{"docs":{"read_only":["search"]}}}),
		json!({"acme":{"docs":{"read_only":[{"name":"search"}]}}}),
		json!({"acme":{"docs":{"read_only":[{"schema_digest":digest}]}}}),
		json!({"acme":{"docs":{"read_only":[{"name":1,"schema_digest":digest}]}}}),
		json!({"acme":{"docs":{"read_only":[{"name":"search","schema_digest":7}]}}}),
		json!({"acme":{"docs":{"read_only":[{"name":"search","schema_digest":digest,"note":"x"}]}}}),
	] {
		assert!(
			!contract_accepts(
				&pool,
				"aidash_agent_bindings_is_valid",
				vec![agent(invalid.clone())]
			)
			.await,
			"{invalid}"
		);
	}
	let migration =
		FilesystemSource::new(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"))
			.all_migrations()
			.await
			.unwrap()
			.into_iter()
			.find(|m| m.app_label == "registry" && m.name == "0045_agent_plugin_settings")
			.unwrap();
	let mut executor =
		reinhardt::db::migrations::DatabaseMigrationExecutor::new(fixture.connection.clone());
	// Act / Assert: without stored settings the reverse restores the 0042 contract.
	executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap();
	for config in &compaction_agents {
		assert!(
			contract_accepts(
				&pool,
				"aidash_agent_bindings_is_valid",
				vec![config.clone()]
			)
			.await,
			"rollback must retain the compaction contract: {config}"
		);
	}
	assert!(
		!contract_accepts(
			&pool,
			"aidash_agent_bindings_is_valid",
			vec![agent(json!({"acme":{"docs":{}}}))]
		)
		.await
	);
	assert!(
		contract_accepts(
			&pool,
			"aidash_agent_bindings_is_valid",
			vec![
				json!({"schema_version":1,"model":{"id":"model","version":"1.0.0"},"instructions":"Work","agent_plugins":[]})
			]
		)
		.await
	);
	executor
		.apply_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap();
	// Arrange: the registry write path stores a definition with settings.
	let lease = DatabaseConnectionLease::register(fixture.connection.clone()).unwrap();
	let mut connection = lease.handle();
	let model = json!({"id":"model","version":"1.0.0","kind":"model",
		"name":{"en":"Plugin fixture"},"description":{"en":"Migration test"},
		"config":{"provider":"openrouter","model_id":"anthropic/model",
			"endpoint":"http://127.0.0.1:1/v1","context_window":32768,"max_output_tokens":4096,
			"modalities":["text"],"cost":{}}});
	Definition::objects()
		.create_with_conn(
			&mut connection,
			&Definition::build()
				.tenant("acme")
				.id("model")
				.version("1.0.0")
				.kind(DefinitionKind::Model)
				.metadata(model.into())
				.finish(),
		)
		.await
		.unwrap();
	let stored = agent(json!({"acme":{"docs":{"tools":["search"]}}}));
	Definition::objects()
		.create_with_conn(
			&mut connection,
			&Definition::build()
				.tenant("acme")
				.id("tooled")
				.version("1.0.0")
				.kind(DefinitionKind::Agent)
				.metadata(
					json!({"id":"tooled","version":"1.0.0","kind":"agent",
						"name":{"en":"Plugin agent"},"description":{"en":"Migration test"},
						"config":stored.clone()})
					.into(),
				)
				.finish(),
		)
		.await
		.unwrap();
	// Act / Assert: the stored settings refuse the rollback before any DDL runs.
	let error = executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap_err();
	assert!(
		error.to_string().contains(
			"registry 0045_agent_plugin_settings cannot be reversed: Agent definitions declare agent_plugin_settings"
		),
		"{error}"
	);
	assert!(
		contract_accepts(&pool, "aidash_agent_bindings_is_valid", vec![stored]).await,
		"the denied rollback must retain the upgraded contract"
	);
}

#[rstest]
#[tokio::test]
async fn agent_plugin_server_secrets_migration_validates_the_secret_and_refuses_rollback_while_stored(
	#[future] fresh_database: MigrationFixture,
) {
	use aidash_server::apps::registry::{models::Definition, services::states::DefinitionKind};
	// Arrange
	let fixture = fresh_database.await;
	fixture
		.migrate_before_goals(REGISTRY_PRUNING_MIGRATIONS)
		.await;
	fixture.tenant_root("acme").await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let agent = |settings: serde_json::Value| {
		json!({"schema_version":1,"model":{"id":"model","version":"1.0.0"},"instructions":"Work",
			"agent_plugin_settings":settings})
	};
	let digest = format!("sha256:{}", "ab01".repeat(16));
	// Assert: `secret` mirrors ServerSecret and leaves every other key to the earlier body.
	for valid in [
		json!({"acme":{"docs":{"secret":{"name":"docs-token"}}}}),
		json!({"acme":{"docs":{"secret":{"name":"docs-token","header":"X-Api-Key"}}}}),
		json!({"acme":{"docs":{"secret":{"name":"docs-token","owner":"personal"}}}}),
		json!({"acme":{"docs":{"secret":{"name":"docs-token","form":"bearer"}}}}),
		json!({"acme":{"docs":{"secret":{"name":"docs-token","header":"Authorization","form":"raw"}}}}),
		json!({"acme":{"docs":{"secret":{"name":"docs-token","header":"Authorization","owner":"any"},
			"tools":["search"],"read_only":[{"name":"search","schema_digest":digest}]},
			"wiki":{"exposure":"eager"}}}),
	] {
		assert!(
			contract_accepts(
				&pool,
				"aidash_agent_bindings_is_valid",
				vec![agent(valid.clone())]
			)
			.await,
			"{valid}"
		);
	}
	for invalid in [
		json!({"acme":{"docs":{"secret":null}}}),
		json!({"acme":{"docs":{"secret":"docs-token"}}}),
		json!({"acme":{"docs":{"secret":{}}}}),
		json!({"acme":{"docs":{"secret":{"name":7}}}}),
		json!({"acme":{"docs":{"secret":{"name":"docs-token","header":null}}}}),
		json!({"acme":{"docs":{"secret":{"name":"docs-token","owner":"shared"}}}}),
		json!({"acme":{"docs":{"secret":{"name":"docs-token","form":"basic"}}}}),
		json!({"acme":{"docs":{"secret":{"name":"docs-token","form":null}}}}),
		json!({"acme":{"docs":{"secret":{"name":"docs-token","scheme":"bearer"}}}}),
		json!({"acme":{"docs":{"secret":{"name":"docs-token"},"tool":["search"]}}}),
		json!({"acme":{"docs":{"secret":{"name":"docs-token"},"read_only":[{"name":"search"}]}}}),
	] {
		assert!(
			!contract_accepts(
				&pool,
				"aidash_agent_bindings_is_valid",
				vec![agent(invalid.clone())]
			)
			.await,
			"{invalid}"
		);
	}
	let migration =
		FilesystemSource::new(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"))
			.all_migrations()
			.await
			.unwrap()
			.into_iter()
			.find(|m| m.app_label == "registry" && m.name == "0073_agent_plugin_server_secrets")
			.unwrap();
	let mut executor =
		reinhardt::db::migrations::DatabaseMigrationExecutor::new(fixture.connection.clone());
	let with_secret = agent(json!({"acme":{"docs":{"secret":{"name":"docs-token"}}}}));
	// Act / Assert: without stored secrets the reverse restores the earlier contract.
	executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap();
	assert!(
		!contract_accepts(
			&pool,
			"aidash_agent_bindings_is_valid",
			vec![with_secret.clone()]
		)
		.await
	);
	assert!(
		contract_accepts(
			&pool,
			"aidash_agent_bindings_is_valid",
			vec![agent(json!({"acme":{"docs":{"tools":["search"]}}}))]
		)
		.await
	);
	executor
		.apply_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap();
	// Arrange: the registry write path stores a definition naming a server secret.
	let lease = DatabaseConnectionLease::register(fixture.connection.clone()).unwrap();
	let mut connection = lease.handle();
	let model = json!({"id":"model","version":"1.0.0","kind":"model",
		"name":{"en":"Plugin fixture"},"description":{"en":"Migration test"},
		"config":{"provider":"openrouter","model_id":"anthropic/model",
			"endpoint":"http://127.0.0.1:1/v1","context_window":32768,"max_output_tokens":4096,
			"modalities":["text"],"cost":{}}});
	Definition::objects()
		.create_with_conn(
			&mut connection,
			&Definition::build()
				.tenant("acme")
				.id("model")
				.version("1.0.0")
				.kind(DefinitionKind::Model)
				.metadata(model.into())
				.finish(),
		)
		.await
		.unwrap();
	Definition::objects()
		.create_with_conn(
			&mut connection,
			&Definition::build()
				.tenant("acme")
				.id("secreted")
				.version("1.0.0")
				.kind(DefinitionKind::Agent)
				.metadata(
					json!({"id":"secreted","version":"1.0.0","kind":"agent",
						"name":{"en":"Plugin agent"},"description":{"en":"Migration test"},
						"config":with_secret.clone()})
					.into(),
				)
				.finish(),
		)
		.await
		.unwrap();
	// Act / Assert: the stored secret refuses the rollback before any DDL runs.
	let error = executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap_err();
	assert!(
		error.to_string().contains(
			"registry 0071 cannot be reversed: Agent definitions name Agent Plugin server secrets"
		),
		"{error}"
	);
	assert!(
		contract_accepts(&pool, "aidash_agent_bindings_is_valid", vec![with_secret]).await,
		"the denied rollback must retain the upgraded contract"
	);
}

#[rstest]
#[tokio::test]
async fn harness_contract_rollback_refuses_stored_packages_and_snapshots(
	#[future] fresh_database: MigrationFixture,
) {
	let fixture = fresh_database.await;
	fixture.migrate().await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let migration =
		FilesystemSource::new(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"))
			.all_migrations()
			.await
			.unwrap()
			.into_iter()
			.find(|m| m.app_label == "registry" && m.name == "0050_harness_contract")
			.unwrap();
	let mut executor =
		reinhardt::db::migrations::DatabaseMigrationExecutor::new(fixture.connection.clone());
	// The fixture inserts directly, outside the Marketplace publication workflow.
	sqlx::query("ALTER TABLE marketplace_versions DISABLE TRIGGER USER")
		.execute(&pool)
		.await
		.unwrap();
	let manifest =
		json!({"entity":{"kind":"agent","config":{"harness_contract":"structured@3"}}}).to_string();
	sqlx::query("INSERT INTO marketplace_versions (key, document, repository, owner, package_id, version, kind, source_id, source_version, source_content) VALUES ('fixture', $1, 'r', 'o', 'p', '1', 'agent', 'a', '1', '')")
		.bind(json!({"manifest_source":manifest})).execute(&pool).await.unwrap();
	let error = executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap_err();
	assert!(
		error
			.to_string()
			.contains("packages declare harness_contract"),
		"{error}"
	);
	sqlx::query("DELETE FROM marketplace_versions WHERE key = 'fixture'")
		.execute(&pool)
		.await
		.unwrap();
	// The guard reads the table under its name before #1009; a stand-in holds
	// the Run snapshots, apart from the Task executions' lifecycle constraints.
	sqlx::query("CREATE TABLE public.runs (context jsonb NOT NULL)")
		.execute(&pool)
		.await
		.unwrap();
	for snapshot in [
		json!({"definitions":[{"definition":{"kind":"agent","config":{"harness_contract":"legacy@1"}}}]}),
		json!({"foreign_agents":[{"definitions":[{"definition":{"kind":"agent","config":{"harness_contract":"structured@3"}}}]}]}),
	] {
		sqlx::query("INSERT INTO public.runs (context) VALUES ($1)")
			.bind(json!({"binding_snapshot":snapshot}))
			.execute(&pool)
			.await
			.unwrap();
		let error = executor
			.rollback_migrations(std::slice::from_ref(&migration))
			.await
			.unwrap_err();
		assert!(
			error
				.to_string()
				.contains("Runs pin Agent definitions declaring harness_contract"),
			"{error}"
		);
		sqlx::query("DELETE FROM public.runs")
			.execute(&pool)
			.await
			.unwrap();
	}
	executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap();
	executor
		.apply_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap();
	fixture.tenant_root("acme").await;
	let lease = DatabaseConnectionLease::register(fixture.connection.clone()).unwrap();
	let mut connection = lease.handle();
	use aidash_server::apps::registry::{models::Definition, services::states::DefinitionKind};
	let model = json!({"id":"model","version":"1.0.0","kind":"model",
		"name":{"en":"Model"},"description":{"en":"Migration test"},
		"config":{"provider":"openrouter","model_id":"anthropic/model",
			"endpoint":"http://127.0.0.1:1/v1","context_window":32768,"provider_max_output_tokens":4096,
			"modalities":["text"],"cost":{}}});
	Definition::objects()
		.create_with_conn(
			&mut connection,
			&Definition::build()
				.tenant("acme")
				.id("model")
				.version("1.0.0")
				.kind(DefinitionKind::Model)
				.metadata(model.into())
				.finish(),
		)
		.await
		.unwrap();
	let config = json!({"schema_version":1,"model":{"id":"model","version":"1.0.0"},"instructions":"Work","harness_contract":"legacy@1"});
	Definition::objects().create_with_conn(&mut connection, &Definition::build()
		.tenant("acme").id("agent").version("1.0.0").kind(DefinitionKind::Agent)
		.metadata(json!({"id":"agent","version":"1.0.0","kind":"agent","name":{"en":"Agent"},"description":{"en":"Migration test"},"config":config}).into()).finish()).await.unwrap();
	let error = executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap_err();
	assert!(
		error
			.to_string()
			.contains("Agent definitions declare harness_contract"),
		"{error}"
	);
}

#[rstest]
#[tokio::test]
async fn removed_harness_contracts_refuse_the_upgrade_while_still_stored(
	#[future] fresh_database: MigrationFixture,
) {
	use aidash_server::apps::registry::{models::Definition, services::states::DefinitionKind};
	// Arrange
	let fixture = fresh_database.await;
	fixture
		.migrate_before_goals(REGISTRY_PRUNING_MIGRATIONS)
		.await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let migration =
		FilesystemSource::new(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"))
			.all_migrations()
			.await
			.unwrap()
			.into_iter()
			.find(|m| {
				m.app_label == "registry" && m.name == "0055_remove_structured_harness_contracts"
			})
			.unwrap();
	let mut executor =
		reinhardt::db::migrations::DatabaseMigrationExecutor::new(fixture.connection.clone());
	let agent = |contract: &str| {
		json!({"schema_version":1,"model":{"id":"model","version":"1.0.0"},"instructions":"Work",
			"projection_version":"native","harness_contract":contract})
	};
	// The upgraded validator accepts only the kept versions.
	for (contract, accepted) in [
		("legacy@1", true),
		("structured@1", false),
		("structured@2", false),
		("structured@3", true),
	] {
		assert_eq!(
			contract_accepts(
				&pool,
				"aidash_agent_bindings_is_valid",
				vec![agent(contract)]
			)
			.await,
			accepted,
			"{contract}"
		);
	}
	// Rollback restores the 0054 validator.
	executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap();
	assert!(
		contract_accepts(
			&pool,
			"aidash_agent_bindings_is_valid",
			vec![agent("structured@1")]
		)
		.await
	);
	// Act / Assert: a package declaring a removed version refuses the upgrade.
	// The fixture inserts directly, outside the Marketplace publication workflow.
	sqlx::query("ALTER TABLE marketplace_versions DISABLE TRIGGER USER")
		.execute(&pool)
		.await
		.unwrap();
	let manifest =
		json!({"entity":{"kind":"agent","config":{"harness_contract":"structured@1"}}}).to_string();
	sqlx::query("INSERT INTO marketplace_versions (key, document, repository, owner, package_id, version, kind, source_id, source_version, source_content) VALUES ('fixture', $1, 'r', 'o', 'p', '1', 'agent', 'a', '1', '')")
		.bind(json!({"manifest_source":manifest})).execute(&pool).await.unwrap();
	let error = executor
		.apply_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap_err();
	assert!(
		error
			.to_string()
			.contains("packages declare structured@1 or structured@2"),
		"{error}"
	);
	assert!(
		contract_accepts(
			&pool,
			"aidash_agent_bindings_is_valid",
			vec![agent("structured@1")]
		)
		.await,
		"the refused upgrade must keep the earlier validator"
	);
	sqlx::query("DELETE FROM marketplace_versions WHERE key = 'fixture'")
		.execute(&pool)
		.await
		.unwrap();
	// An Agent definition declaring a removed version refuses the upgrade.
	fixture.tenant_root("acme").await;
	let lease = DatabaseConnectionLease::register(fixture.connection.clone()).unwrap();
	let mut connection = lease.handle();
	let model = json!({"id":"model","version":"1.0.0","kind":"model",
		"name":{"en":"Model"},"description":{"en":"Migration test"},
		"config":{"provider":"openrouter","model_id":"anthropic/model",
			"endpoint":"http://127.0.0.1:1/v1","context_window":32768,"max_output_tokens":4096,
			"modalities":["text"],"cost":{}}});
	Definition::objects()
		.create_with_conn(
			&mut connection,
			&Definition::build()
				.tenant("acme")
				.id("model")
				.version("1.0.0")
				.kind(DefinitionKind::Model)
				.metadata(model.into())
				.finish(),
		)
		.await
		.unwrap();
	let stored = Definition::build()
		.tenant("acme")
		.id("agent")
		.version("1.0.0")
		.kind(DefinitionKind::Agent)
		.metadata(
			json!({"id":"agent","version":"1.0.0","kind":"agent","name":{"en":"Agent"},
				"description":{"en":"Migration test"},"config":agent("structured@2")})
			.into(),
		)
		.finish();
	Definition::objects()
		.create_with_conn(&mut connection, &stored)
		.await
		.unwrap();
	let error = executor
		.apply_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap_err();
	assert!(
		error
			.to_string()
			.contains("Agent definitions declare structured@1 or structured@2"),
		"{error}"
	);
	sqlx::query("DELETE FROM registry WHERE kind = 'agent'")
		.execute(&pool)
		.await
		.unwrap();
	// The guard reads the table under its name before #1009; a stand-in holds
	// the Run snapshots, apart from the Task executions' lifecycle constraints.
	sqlx::query("CREATE TABLE public.runs (context jsonb NOT NULL)")
		.execute(&pool)
		.await
		.unwrap();
	for snapshot in [
		json!({"definitions":[{"definition":{"kind":"agent","config":{"harness_contract":"structured@1"}}}]}),
		json!({"foreign_agents":[{"definitions":[{"definition":{"kind":"agent","config":{"harness_contract":"structured@2"}}}]}]}),
	] {
		sqlx::query("INSERT INTO public.runs (context) VALUES ($1)")
			.bind(json!({"binding_snapshot":snapshot}))
			.execute(&pool)
			.await
			.unwrap();
		let error = executor
			.apply_migrations(std::slice::from_ref(&migration))
			.await
			.unwrap_err();
		assert!(
			error
				.to_string()
				.contains("Runs pin Agent definitions declaring structured@1 or structured@2"),
			"{error}"
		);
		sqlx::query("DELETE FROM public.runs")
			.execute(&pool)
			.await
			.unwrap();
	}
	// With nothing stored, the upgrade applies and rejects the removed versions.
	executor
		.apply_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap();
	assert!(
		!contract_accepts(
			&pool,
			"aidash_agent_bindings_is_valid",
			vec![agent("structured@1")]
		)
		.await
	);
}

#[rstest]
#[tokio::test]
async fn agent_plugin_copies_key_by_tenant_and_digest_and_check_their_documents(
	#[future] fresh_database: MigrationFixture,
) {
	use aidash_server::apps::registry::models::AgentPluginCopy;
	// Arrange
	let fixture = fresh_database.await;
	fixture.migrate().await;
	fixture.tenant_root("acme").await;
	fixture.tenant_root("globex").await;
	let lease = DatabaseConnectionLease::register(fixture.connection.clone()).unwrap();
	let mut connection = lease.handle();
	let digest = format!("sha256:{}", "cd23".repeat(16));
	let copy = |tenant: &str, digest: &str, plugin: serde_json::Value, files: serde_json::Value| {
		AgentPluginCopy::build()
			.tenant(tenant)
			.digest(digest)
			.name("tools")
			.source("https://github.com/acme/tools/tree/0123456789abcdef0123456789abcdef01234567")
			.plugin(plugin.into())
			.files(files.into())
			.denied(json!([]).into())
			.entitlement_expires_at(None)
			.finish()
	};
	let plugin = json!({"digest":digest,"manifest":{"name":"tools"}});
	// Act
	let created = AgentPluginCopy::objects()
		.create_with_conn(
			&mut connection,
			&copy("acme", &digest, plugin.clone(), json!([])),
		)
		.await;
	let other_tenant = AgentPluginCopy::objects()
		.create_with_conn(
			&mut connection,
			&copy("globex", &digest, plugin.clone(), json!([])),
		)
		.await;
	let duplicate = AgentPluginCopy::objects()
		.create_with_conn(
			&mut connection,
			&copy("acme", &digest, plugin.clone(), json!([])),
		)
		.await;
	let unknown_tenant = AgentPluginCopy::objects()
		.create_with_conn(
			&mut connection,
			&copy("initech", &digest, plugin.clone(), json!([])),
		)
		.await;
	let bad_digest = AgentPluginCopy::objects()
		.create_with_conn(
			&mut connection,
			&copy(
				"acme",
				"sha256:ABCD",
				json!({"digest":"sha256:ABCD"}),
				json!([]),
			),
		)
		.await;
	let other_digest = format!("sha256:{}", "ef45".repeat(16));
	let mismatched = AgentPluginCopy::objects()
		.create_with_conn(
			&mut connection,
			&copy("acme", &other_digest, plugin.clone(), json!([])),
		)
		.await;
	let files_not_array = AgentPluginCopy::objects()
		.create_with_conn(
			&mut connection,
			&copy(
				"acme",
				&other_digest,
				json!({"digest":other_digest}),
				json!({}),
			),
		)
		.await;
	// Assert
	assert!(created.is_ok(), "{created:?}");
	assert!(other_tenant.is_ok(), "{other_tenant:?}");
	assert!(duplicate.is_err(), "a Tenant keeps one copy per digest");
	assert!(
		unknown_tenant.is_err(),
		"the Tenant must have a root record"
	);
	assert!(
		bad_digest.is_err(),
		"the digest is sha256: and lowercase hex"
	);
	assert!(
		mismatched.is_err(),
		"the plugin document carries the key's digest"
	);
	assert!(files_not_array.is_err(), "files are an array");
}

#[rstest]
#[tokio::test]
async fn degraded_context_migration_admits_only_workspace_opt_ins_and_refuses_rollback_while_stored(
	#[future] fresh_database: MigrationFixture,
) {
	use aidash_server::apps::registry::{models::Definition, services::states::DefinitionKind};
	// Arrange
	let fixture = fresh_database.await;
	fixture.migrate().await;
	fixture.tenant_root("acme").await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let source = |source: serde_json::Value| json!({"schema_version":1,"source":source});
	let accepts = |config: serde_json::Value, kind: &'static str| {
		let pool = pool.clone();
		async move {
			contract_accepts(&pool, "aidash_context_is_valid", vec![config, json!(kind)]).await
		}
	};
	let degrade = source(json!({"adapter":"workspace_retrieval","on_unavailable":"degrade"}));
	// Assert: only workspace_retrieval may declare pause or degrade (ADR 0059).
	for valid in [
		source(json!({"adapter":"workspace_retrieval"})),
		source(json!({"adapter":"workspace_retrieval","on_unavailable":"pause"})),
		degrade.clone(),
	] {
		assert!(accepts(valid.clone(), "source").await, "{valid}");
	}
	for (invalid, kind) in [
		(
			source(json!({"adapter":"workspace_retrieval","on_unavailable":"skip"})),
			"source",
		),
		(
			source(json!({"adapter":"workspace_retrieval","on_unavailable":null})),
			"source",
		),
		(
			source(json!({"adapter":"workspace_retrieval","on_unavailable":true})),
			"source",
		),
		(
			source(json!({"adapter":"semantic_memory","on_unavailable":"degrade"})),
			"memory",
		),
	] {
		assert!(!accepts(invalid.clone(), kind).await, "{invalid}");
	}
	let migration =
		FilesystemSource::new(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"))
			.all_migrations()
			.await
			.unwrap()
			.into_iter()
			.find(|m| m.app_label == "registry" && m.name == "0032_degraded_context")
			.unwrap();
	let mut executor =
		reinhardt::db::migrations::DatabaseMigrationExecutor::new(fixture.connection.clone());
	// Act / Assert: without stored opt-ins the reverse restores the 0011 validator.
	executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap();
	assert!(accepts(source(json!({"adapter":"workspace_retrieval"})), "source").await);
	assert!(!accepts(degrade.clone(), "source").await);
	executor
		.apply_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap();
	// Arrange: the registry write path stores an opted-in source.
	let lease = DatabaseConnectionLease::register(fixture.connection.clone()).unwrap();
	let mut connection = lease.handle();
	Definition::objects()
		.create_with_conn(
			&mut connection,
			&Definition::build()
				.tenant("acme")
				.id("workspace")
				.version("1.0.0")
				.kind(DefinitionKind::Source)
				.metadata(
					json!({"id":"workspace","version":"1.0.0","kind":"source",
						"name":{"en":"Workspace"},"description":{"en":"Migration test"},
						"config":degrade.clone()})
					.into(),
				)
				.finish(),
		)
		.await
		.unwrap();
	// Act / Assert: the stored opt-in refuses the rollback before any DDL runs.
	let error = executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap_err();
	assert!(
		error
			.to_string()
			.contains("registry 0032_degraded_context cannot be reversed: 1 Definitions"),
		"{error}"
	);
	assert!(
		accepts(degrade, "source").await,
		"the denied rollback must retain the upgraded validator"
	);
}

#[rstest]
#[tokio::test]
async fn model_streaming_migration_composes_with_deferred_exposure_guard(
	#[future] fresh_database: MigrationFixture,
) {
	// Arrange
	let fixture = fresh_database.await;
	fixture.migrate_before_tenant_registry().await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let query = Query::select()
		.expr(Expr::cust(
			"pg_get_functiondef('public.guard_installation_config()'::regprocedure)",
		))
		.to_string(PostgresQueryBuilder);
	// The later 0021_tool_parallelism appends `tool_parallelism` to this allowlist.
	let exposure = "'remove_default','cluster','max_steps','exposure','tool_parallelism']::text[]";
	let upgraded: String = sqlx::query_scalar(&query).fetch_one(&pool).await.unwrap();
	assert!(upgraded.contains(exposure), "{upgraded}");
	assert!(
		upgraded.contains("'streaming','stream_stall_timeout_secs'"),
		"{upgraded}"
	);
	let migration =
		FilesystemSource::new(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"))
			.all_migrations()
			.await
			.unwrap()
			.into_iter()
			.find(|m| m.app_label == "registry" && m.name == "0020_model_streaming_config")
			.unwrap();
	let mut executor =
		reinhardt::db::migrations::DatabaseMigrationExecutor::new(fixture.connection.clone());
	// Act
	executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap();
	// Assert: rollback withdraws only the streaming checks, keeping 0019's guard.
	let restored: String = sqlx::query_scalar(&query).fetch_one(&pool).await.unwrap();
	assert!(restored.contains(exposure), "{restored}");
	assert!(!restored.contains("stream"), "{restored}");
}

#[rstest]
#[tokio::test]
async fn binding_memory_merge_preserves_native_packages_and_restores_legacy_descriptors(
	#[future] fresh_database: MigrationFixture,
) {
	use sha2::{Digest, Sha256};
	let fixture = fresh_database.await;
	fixture.migrate_before_tenant_registry().await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let reference = |id: &str| json!({"id":id,"version":"1.0.0"});
	let zero = json!({"input_per_million":0,"output_per_million":0});
	let provider = json!({"engine":"hindsight_rust","policy":{
            "extraction":reference("fixture-model"),"derivation":reference("fixture-model"),"reflection":reference("fixture-model"),"embedding":reference("native-embedding"),"reranker":reference("native-reranker"),"tokenizer":reference("native-tokenizer"),
            "prices":{"extraction":zero,"derivation":zero,"reflection":zero,"embedding":zero,"reranker":zero},
            "retention":{"unit_max_age_days":null,"candidate_days":7,"history_days":30,"history_versions":16,"model_result_days":7,"backup_days":7,"purge_after_seconds":60,"purge_batch":32,"max_unit_records":128,"max_model_operations":1024},
            "bounds":{"max_unit_bytes":8192,"max_input_bytes":8192,"max_units":16,"max_candidates":8,"max_entities":8,"max_evidence":8,"max_links":8,"max_graph_hops":3,"max_graph_visits":32,"max_results":4,"max_context_tokens":8192,"max_model_calls":4,"max_model_tokens":8192,"max_cost_micros":10000,"max_retries":2,"max_call_seconds":30},
            "semantic_link_min_similarity_millionths":700000,"learn_from_runs":false,"maintain_observations":false,"refresh_mental_models":false}});
	let source = json!({"scope":"participant","memory":reference("native"),"max_tokens":4096});
	for (kind, config) in [("memory", provider.clone()), ("source", source.clone())] {
		let id = format!("native-{kind}-package");
		let manifest = json!({"entity":{"id":id,"version":"1.0.0","kind":kind,"name":{"en":"Native"},"description":{"en":"Fixture"},"schema":{},"config":config},"author":"fixture","permissions":[],"dependencies":[]});
		assert!(
			contract_accepts(
				&pool,
				"aidash_binding_package_is_valid",
				vec![manifest.clone(), json!(id), json!("1.0.0")]
			)
			.await
		);
		// The legacy table predates Issue #243, which removed its ORM model.
		let text = serde_json::to_string(&manifest).unwrap();
		sqlx::query(
			"INSERT INTO packages (id, version, manifest, digest, manifest_source) VALUES ($1, '1.0.0', $2, $3, $4)",
		)
		.bind(&id)
		.bind(&manifest)
		.bind(format!("sha256:{:x}", Sha256::digest(text.as_bytes())))
		.bind(&text)
		.execute(&pool)
		.await
		.unwrap();
	}
	let mut invalid = provider.clone();
	invalid["policy"]["unexpected"] = json!(true);
	assert!(
		!contract_accepts(
			&pool,
			"aidash_native_context_is_valid",
			vec![invalid, json!("memory")]
		)
		.await
	);
	let mut invalid = source;
	invalid["max_tokens"] = json!(0);
	assert!(
		!contract_accepts(
			&pool,
			"aidash_native_context_is_valid",
			vec![invalid, json!("source")]
		)
		.await
	);
	let current = retired_memory_descriptor("memory_mutate");
	let mut legacy = current.clone();
	legacy["operation"] = json!("memory_write");
	legacy["default_alias"] = json!("memory_write");
	assert!(contract_accepts(&pool, "aidash_descriptor_is_valid", vec![current.clone()]).await);
	assert!(!contract_accepts(&pool, "aidash_descriptor_is_valid", vec![legacy.clone()]).await);
	let migrations =
		FilesystemSource::new(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"))
			.all_migrations()
			.await
			.unwrap();
	let migration = migrations
		.into_iter()
		.find(|m| m.app_label == "registry" && m.name == "0015_binding_memory_merge")
		.unwrap();
	let mut executor =
		reinhardt::db::migrations::DatabaseMigrationExecutor::new(fixture.connection.clone());
	executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap();
	assert!(contract_accepts(&pool, "aidash_descriptor_is_valid", vec![legacy.clone()]).await);
	assert!(!contract_accepts(&pool, "aidash_descriptor_is_valid", vec![current.clone()]).await);
	executor.apply_migrations(&[migration]).await.unwrap();
	assert!(contract_accepts(&pool, "aidash_descriptor_is_valid", vec![current]).await);
	assert!(!contract_accepts(&pool, "aidash_descriptor_is_valid", vec![legacy]).await);
}

#[rstest]
#[case::retention(
	"0027_memory_retention_lookup",
	"memory_unit_retention",
	"idx_memory_unit_retention_bank_id_dormant_policy_pinned",
	"USING btree (bank_id, dormant_policy, pinned)"
)]
#[case::run_reads_by_unit(
	"0029_memory_run_read_lookup",
	"memory_run_reads",
	"idx_memory_run_reads_unit_id_run_id_revision",
	"USING btree (unit_id, run_id, revision)"
)]
#[tokio::test]
async fn memory_lookup_index_upgrades_and_reverses_without_rewriting_tables(
	#[future] fresh_database: MigrationFixture,
	#[case] name: &str,
	#[case] table: &str,
	#[case] index: &str,
	#[case] definition: &str,
) {
	let fixture = fresh_database.await;
	let migrations =
		FilesystemSource::new(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"))
			.all_migrations()
			.await
			.unwrap();
	let lookup = migrations
		.iter()
		.find(|migration| migration.app_label == "knowledge" && migration.name == name)
		.unwrap()
		.clone();
	// The baseline omits the lookup and every migration that depends on it, so
	// later knowledge migrations never run ahead of their missing parent.
	let mut excluded = vec![(lookup.app_label.to_string(), lookup.name.to_string())];
	loop {
		let descendants: Vec<_> = migrations
			.iter()
			.filter(|migration| {
				let key = (migration.app_label.to_string(), migration.name.to_string());
				!excluded.contains(&key)
					&& migration
						.dependencies
						.iter()
						.any(|(app, name)| excluded.contains(&(app.to_string(), name.to_string())))
			})
			.map(|migration| (migration.app_label.to_string(), migration.name.to_string()))
			.collect();
		if descendants.is_empty() {
			break;
		}
		excluded.extend(descendants);
	}
	let baseline: Vec<_> = migrations
		.into_iter()
		.filter(|migration| {
			!excluded.contains(&(migration.app_label.to_string(), migration.name.to_string()))
		})
		.collect();
	let mut executor =
		reinhardt::db::migrations::DatabaseMigrationExecutor::new(fixture.connection.clone());
	executor.apply_migrations(&baseline).await.unwrap();
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let query = Query::select()
		.column(Alias::new("indexdef"))
		.from((Alias::new("pg_catalog"), Alias::new("pg_indexes")))
		.and_where(Expr::col("schemaname").eq("public"))
		.and_where(Expr::col("tablename").eq(table))
		.and_where(Expr::col("indexname").eq(index))
		.to_string(PostgresQueryBuilder);
	assert!(
		sqlx::query_scalar::<_, String>(&query)
			.fetch_all(&pool)
			.await
			.unwrap()
			.is_empty()
	);
	executor
		.apply_migrations(std::slice::from_ref(&lookup))
		.await
		.unwrap();
	let created: Vec<String> = sqlx::query_scalar(&query).fetch_all(&pool).await.unwrap();
	assert_eq!(created.len(), 1);
	assert!(created[0].contains(definition), "{}", created[0]);
	executor
		.rollback_migrations(std::slice::from_ref(&lookup))
		.await
		.unwrap();
	assert!(
		sqlx::query_scalar::<_, String>(&query)
			.fetch_all(&pool)
			.await
			.unwrap()
			.is_empty()
	);
	executor.apply_migrations(&[lookup]).await.unwrap();
	let reapplied: Vec<String> = sqlx::query_scalar(&query).fetch_all(&pool).await.unwrap();
	assert_eq!(reapplied, created);
}

#[rstest]
#[tokio::test]
async fn deferred_exposure_contract_rejects_retired_budget_keys(
	#[future] fresh_database: MigrationFixture,
) {
	let fixture = fresh_database.await;
	fixture.migrate().await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let agent = |exposure: serde_json::Value| json!({"model":{"id":"fixture-model","version":"1.0.0"},"instructions":"Assist.","exposure":exposure});
	assert!(
		contract_accepts(
			&pool,
			"aidash_agent_bindings_is_valid",
			vec![agent(json!({"version":"deferred@1"}))]
		)
		.await
	);
	for budget in ["metadata_bytes", "schema_bytes", "skill_bytes"] {
		for value in [json!(4096), serde_json::Value::Null] {
			let mut exposure = json!({"version":"deferred@1"});
			exposure[budget] = value;
			assert!(
				!contract_accepts(
					&pool,
					"aidash_agent_bindings_is_valid",
					vec![agent(exposure)]
				)
				.await,
				"{budget}"
			);
		}
	}
	let descriptor = |operation: &str| {
		json!({
			"registry_deployment": "aidash://fixture",
			"provider": "core.exposure@1",
			"operation": operation,
			"default_alias": operation,
			"tier": "builtin",
			"narrow": {},
		})
	};
	assert!(
		contract_accepts(
			&pool,
			"aidash_descriptor_is_valid",
			vec![descriptor("capability_load")]
		)
		.await
	);
	// Historical `aidash.capability_unload@1.0.0` descriptors remain admissible in
	// storage so Cell moves, shared refreshes, and backup restores never fail CHECK 23514;
	// new Tool registration and execution refuse `capability_unload` at ingress (ADR 0272).
	assert!(
		contract_accepts(
			&pool,
			"aidash_descriptor_is_valid",
			vec![descriptor("capability_unload")]
		)
		.await
	);
}

#[rstest]
#[tokio::test]
async fn retiring_exposure_budgets_and_unload_rewrites_saved_agents_and_roundtrips(
	#[future] fresh_database: MigrationFixture,
) {
	let fixture = fresh_database.await;
	fixture
		.migrate_excluding(&[("registry", "0138_retire_exposure_budgets_and_unload")])
		.await;
	fixture.tenant_root("acme").await;
	let pool = PgPool::connect(&fixture.url).await.unwrap();
	let legacy_agent = |id: &str| {
		json!({
			"id": id,
			"version": "1.0.0",
			"kind": "agent",
			"name": {"en": "Legacy deferred agent"},
			"description": {"en": "Carries pre-0138 budgets and unload binding"},
			"schema": {},
			"binding_normalization": {
				"schema_version": 1,
				"registry_deployment": "aidash://fixture",
				"bindings": []
			},
			"config": {
				"model": {"id": "fixture-model", "version": "1.0.0"},
				"instructions": "Assist.",
				"exposure": {
					"version": "deferred@1",
					"metadata_bytes": 4096,
					"schema_bytes": 16384,
					"skill_bytes": 32768
				},
				"bindings": [
					{
						"kind": "tool",
						"target": {"registry_deployment": "aidash://fixture", "id": "aidash.capability_unload", "version": "1.0.0"},
						"alias": "capability_unload",
						"narrow": {}
					},
					{
						"kind": "tool",
						"target": {"registry_deployment": "aidash://fixture", "id": "aidash.file_read", "version": "1.0.0"},
						"alias": "file_read",
						"narrow": {}
					}
				]
			}
		})
	};
	let mut tx = aidash_server::database::scope::begin_fixture_deployment(&pool)
		.await
		.unwrap();
	let fixture_model = json!({
		"id": "fixture-model",
		"version": "1.0.0",
		"kind": "model",
		"name": {"en": "Fixture model"},
		"description": {"en": "Migration fixture model"},
		"schema": {},
		"config": {
			"provider": "openrouter",
			"model_id": "anthropic/model",
			"endpoint": "http://127.0.0.1:1/v1",
			"context_window": 32768,
			"provider_max_output_tokens": 4096,
			"modalities": ["text"],
			"cost": {}
		}
	});
	let legacy_unload_tool = serde_json::to_value(
		aidash_domain::registry::bindings::canonical_retired_capability_unload("aidash://fixture"),
	)
	.unwrap();
	sqlx::query(
		"INSERT INTO public.registry (tenant, id, version, kind, metadata) VALUES ('acme', 'aidash.capability_unload', '1.0.0', 'tool', $1)",
	)
	.bind(legacy_unload_tool.clone())
	.execute(&mut *tx)
	.await
	.unwrap();
	sqlx::query(
		"INSERT INTO public.registry (tenant, id, version, kind, metadata) VALUES ('acme', 'fixture-model', '1.0.0', 'model', $1)",
	)
	.bind(fixture_model)
	.execute(&mut *tx)
	.await
	.unwrap();
	let mut mkt_agent = legacy_agent("mkt-agent");
	mkt_agent["installation"] = json!({"contract": "1"});
	sqlx::query("ALTER TABLE public.registry DISABLE TRIGGER marketplace_registry_fence")
		.execute(&mut *tx)
		.await
		.unwrap();
	for (id, entry) in [
		("legacy-agent", legacy_agent("legacy-agent")),
		("mkt-agent", mkt_agent),
	] {
		sqlx::query(
			"INSERT INTO public.registry (tenant, id, version, kind, metadata) VALUES ('acme', $1, '1.0.0', 'agent', $2)",
		)
		.bind(id)
		.bind(entry)
		.execute(&mut *tx)
		.await
		.unwrap();
	}
	sqlx::query("ALTER TABLE public.registry ENABLE TRIGGER marketplace_registry_fence")
		.execute(&mut *tx)
		.await
		.unwrap();
	sqlx::query(
		"INSERT INTO public.registry_requests (tenant, principal, key, request, entity_id) VALUES ('acme', 'alice', $1, $2, 'req-agent')",
	)
	.bind(uuid::Uuid::now_v7())
	.bind(legacy_agent("req-agent"))
	.execute(&mut *tx)
	.await
	.unwrap();
	let mut draft_agent = legacy_agent("draft-agent");
	draft_agent["config"]["bindings"]
		.as_array_mut()
		.unwrap()
		.push(json!({
			"kind": "tool",
			"target": {"registry_deployment": "aidash://fixture", "id": "aidash.capability_load", "version": "1.0.0"},
			"narrow": {}
		}));
	sqlx::query(
		"INSERT INTO public.agent_drafts (id, tenant, owner, managed_id, entry, documents) VALUES ($1, 'acme', 'alice', 'draft', $2, '[]'::jsonb)",
	)
	.bind(uuid::Uuid::now_v7())
	.bind(draft_agent)
	.execute(&mut *tx)
	.await
	.unwrap();
	let mut legacy_gen_template = legacy_agent("gen-agent");
	legacy_gen_template["config"]["bindings"]
		.as_array_mut()
		.unwrap()
		.push(json!({
			"kind": "tool",
			"target": {"registry_deployment": "aidash://fixture", "id": "aidash.capability_load", "version": "1.0.0"},
			"narrow": {}
		}));
	let legacy_generation_spec = json!({
		"template": legacy_gen_template
	});
	sqlx::query("INSERT INTO public.authorization_bundles (tenant, revision, document) VALUES ('acme', 1, '{\"tenant\":\"acme\",\"subjects\":{},\"policies\":[]}'::jsonb) ON CONFLICT DO NOTHING")
		.execute(&mut *tx)
		.await
		.unwrap();
	let gen_cred = Uuid::new_v4();
	sqlx::query("INSERT INTO public.authorization_credentials (id, tenant, subject, token_hash, expires_at, issued_by) VALUES ($1, 'acme', 'alice', $2, now() + interval '1 hour', 'fixture')")
		.bind(gen_cred)
		.bind(vec![0_u8; 32])
		.execute(&mut *tx)
		.await
		.unwrap();
	sqlx::query(
		"INSERT INTO public.generation_policies (tenant, id, revision, spec) VALUES ('acme', 'legacy-gen-policy', 1, $1)",
	)
	.bind(&legacy_generation_spec)
	.execute(&mut *tx)
	.await
	.unwrap();
	sqlx::query(
		"INSERT INTO public.generation_policy_history (tenant, policy_id, revision, spec, actor) VALUES ('acme', 'legacy-gen-policy', 1, $1, 'alice')",
	)
	.bind(&legacy_generation_spec)
	.execute(&mut *tx)
	.await
	.unwrap();
	let gen_req_id = Uuid::new_v4();
	let gen_node = aidash_domain::nodes::NodeName::derived("acme").to_string();
	sqlx::query(
		"INSERT INTO public.generation_requests (id, tenant, policy_id, policy_revision, task_id, thread_id, credential_id, root_subject, subject_chain, agent_id, agent_version, definition, status, reason, depth, quota_released, expires_at, home_node, node, foreign_intent) VALUES ($1, 'acme', 'legacy-gen-policy', 1, $2, $3, $4, 'alice', ARRAY['alice'], 'gen-agent', '1.0.0', $5, 'QUEUED', 'migration fixture', 1, false, now() + interval '1 hour', 'aidash://fixture', $6, '{}'::jsonb)",
	)
	.bind(gen_req_id)
	.bind(Uuid::new_v4())
	.bind(Uuid::new_v4())
	.bind(gen_cred)
	.bind(&legacy_generation_spec["template"])
	.bind(&gen_node)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	fixture.migrate().await;

	let mut tx = aidash_server::database::scope::begin_fixture_deployment(&pool)
		.await
		.unwrap();
	let (reg_row, retained): (Value, Value) = sqlx::query_as(
		"SELECT metadata, pre_0138_metadata FROM public.registry WHERE id = 'legacy-agent'",
	)
	.fetch_one(&mut *tx)
	.await
	.unwrap();
	assert_eq!(retained, legacy_agent("legacy-agent"));
	let (mkt_row, projected): (Value, Option<Value>) = sqlx::query_as(
		"SELECT metadata, pre_0138_metadata FROM public.registry WHERE id = 'mkt-agent'",
	)
	.fetch_one(&mut *tx)
	.await
	.unwrap();
	assert!(
		projected.is_none(),
		"installed revisions already preserve this content"
	);
	let req_row: Value = sqlx::query_scalar(
		"SELECT request FROM public.registry_requests WHERE entity_id = 'req-agent'",
	)
	.fetch_one(&mut *tx)
	.await
	.unwrap();
	let draft_row: Value = sqlx::query_scalar(
		"SELECT entry FROM public.agent_drafts WHERE entry->>'id' = 'draft-agent'",
	)
	.fetch_one(&mut *tx)
	.await
	.unwrap();
	let gen_policy_entry: Value = sqlx::query_scalar(
		"SELECT spec->'template' FROM public.generation_policies WHERE tenant = 'acme' AND id = 'legacy-gen-policy'",
	)
	.fetch_one(&mut *tx)
	.await
	.unwrap();
	let gen_history_entry: Value = sqlx::query_scalar(
		"SELECT spec->'template' FROM public.generation_policy_history WHERE tenant = 'acme' AND policy_id = 'legacy-gen-policy' AND revision = 1",
	)
	.fetch_one(&mut *tx)
	.await
	.unwrap();
	let gen_req_entry: Value = sqlx::query_scalar(
		"SELECT definition FROM public.generation_requests WHERE tenant = 'acme' AND id = $1",
	)
	.bind(gen_req_id)
	.fetch_one(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	for row in [&reg_row, &mkt_row, &req_row] {
		assert!(row.get("binding_normalization").is_none(), "{row}");
		let cfg = &row["config"];
		assert_eq!(cfg["exposure"], json!({"version": "deferred@1"}));
		let bindings = cfg["bindings"].as_array().unwrap();
		assert_eq!(bindings.len(), 1, "{cfg}");
		assert_eq!(bindings[0]["target"]["id"], "aidash.file_read");
	}
	for entry_val in [
		draft_row,
		gen_policy_entry,
		gen_history_entry,
		gen_req_entry,
	] {
		assert!(
			entry_val.get("binding_normalization").is_none(),
			"entry-level rewrite must clear stale binding_normalization: {entry_val}"
		);
		let cfg = &entry_val["config"];
		assert_eq!(cfg["exposure"], json!({"version": "deferred@1"}));
		let bindings = cfg["bindings"].as_array().unwrap();
		assert_eq!(bindings.len(), 2, "{cfg}");
		assert_eq!(bindings[0]["target"]["id"], "aidash.file_read");
		assert_eq!(bindings[1]["target"]["id"], "aidash.capability_load");
		assert_eq!(
			bindings[1]["target"]["version"], "1.1.0",
			"mutable drafts, generation templates, and queued definitions must re-pin 1.0.0 exposure tools to 1.1.0"
		);
		let parsed: aidash_domain::registry::AgentConfig =
			serde_json::from_value(cfg.clone()).expect("migrated template/draft must decode");
		assert_eq!(
			parsed.exposure_policy(),
			aidash_domain::exposure::ExposurePolicy::Deferred
		);
	}

	// Active/waiting Run digest preservation (ADR 0272): feeding the exact row
	// rewritten by PostgreSQL migration 0138 through `as_pinned` preserves the
	// pre-0138 pinned digest across execution guard and federation rechecks.
	let saved_legacy: aidash_domain::registry::Entry =
		serde_json::from_value(legacy_agent("legacy-agent")).unwrap();
	let migrated_legacy: aidash_domain::registry::Entry = serde_json::from_value(reg_row).unwrap();
	let saved_digest =
		aidash_domain::registry::rules::digest(&serde_json::to_value(&saved_legacy).unwrap());
	let aligned = aidash_domain::registry::bindings::memory_defaults::as_pinned(
		migrated_legacy.clone(),
		&saved_legacy,
	);
	assert_eq!(
		aidash_domain::registry::rules::digest(&serde_json::to_value(&aligned).unwrap()),
		saved_digest
	);
	let mut copied_norm = migrated_legacy;
	copied_norm.binding_normalization = saved_legacy.binding_normalization.clone();
	let aligned_guard =
		aidash_domain::registry::bindings::memory_defaults::as_pinned(copied_norm, &saved_legacy);
	assert_eq!(
		aidash_domain::registry::rules::digest(&serde_json::to_value(&aligned_guard).unwrap()),
		saved_digest
	);

	// Cell move / shared refresh / restore compatibility (ADR 0272): copying a
	// pre-0138 Tenant's existing `aidash.capability_unload@1.0.0` tool row into a
	// fresh Tenant or destination Cell succeeds without PostgreSQL CHECK 23514.
	fixture.tenant_root("beta").await;
	let mut copy_tx = aidash_server::database::scope::begin_fixture_deployment(&pool)
		.await
		.unwrap();
	let existing_unload: Value = sqlx::query_scalar(
		"SELECT metadata FROM public.registry WHERE tenant = 'acme' AND id = 'aidash.capability_unload' AND version = '1.0.0'",
	)
	.fetch_one(&mut *copy_tx)
	.await
	.unwrap();
	sqlx::query(
		"INSERT INTO public.registry (tenant, id, version, kind, metadata) VALUES ('beta', 'aidash.capability_unload', '1.0.0', 'tool', $1)",
	)
	.bind(existing_unload)
	.execute(&mut *copy_tx)
	.await
	.expect("copying pre-0138 capability_unload row into fresh Cell/Tenant must not fail CHECK");
	copy_tx.commit().await.unwrap();

	// Rolling upgrade compatibility: a persisted pre-0138 Run Context carrying
	// loaded Skill state, `"unloaded_eager": []`, legacy pending `Unload`, and a
	// historical `ExposureEntry` with `withdrawn`/`available_again` decodes cleanly
	// out of PostgreSQL JSONB after migration 0138.
	let mut persisted_pre_0138_context =
		serde_json::to_value(aidash_domain::context::Context::default()).unwrap();
	persisted_pre_0138_context["journal"]["head"] = json!(1);
	persisted_pre_0138_context["history"] = json!([
		{
			"seq": 1,
			"event": {
				"kind": "exposure_entry",
				"entry": {
					"generation": 1,
					"tools": [],
					"skills": [{"alias": "skill_guide_12345678", "text": "Guide body"}],
					"withdrawn": ["old_tool"],
					"available_again": []
				}
			}
		}
	]);
	persisted_pre_0138_context["exposure"] = json!({
		"loaded": [
			{
				"alias": "skill_guide_12345678",
				"kind": "skill",
				"identity": {
					"registry": {
						"registry_deployment": "aidash://fixture",
						"id": "guide",
						"version": "1.0.0"
					}
				},
				"digest": "sha256:guide",
				"step": 1
			}
		],
		"unloaded_eager": [],
		"pending": [{"unload": {"alias": "old_tool"}}],
		"delivery": "in_history",
		"head": {
			"tools": ["capability_describe", "capability_load", "capability_search", "capability_unload", "thread_read"],
			"skills": [],
			"exposed": [["thread_read", "sha256:thread_read"]],
			"index": "",
			"index_omitted": 0
		},
		"head_generation": 1
	});
	let roundtripped: Value = sqlx::query_scalar("SELECT $1::jsonb")
		.bind(persisted_pre_0138_context)
		.fetch_one(&pool)
		.await
		.unwrap();
	let decoded_ctx: aidash_domain::context::Context =
		serde_json::from_value(roundtripped).expect("pre-0138 persisted Context must decode");
	assert_eq!(decoded_ctx.exposure.loaded.len(), 1);
	assert_eq!(decoded_ctx.exposure.loaded[0].alias, "skill_guide_12345678");
	assert!(decoded_ctx.exposure.pending.is_empty());
	assert_eq!(decoded_ctx.history.len(), 1);

	// Reversal restores the pre-0138 validators cleanly, and re-applying restores 0138.
	let migrations =
		FilesystemSource::new(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"))
			.all_migrations()
			.await
			.unwrap();
	let migration = migrations
		.iter()
		.find(|m| m.app_label == "registry" && m.name == "0138_retire_exposure_budgets_and_unload")
		.cloned()
		.unwrap();
	let mut executor =
		reinhardt::db::migrations::DatabaseMigrationExecutor::new(fixture.connection.clone());
	let budget_agent = json!({
		"model": {"id": "fixture-model", "version": "1.0.0"},
		"instructions": "Assist.",
		"exposure": {"version": "deferred@1", "schema_bytes": 4096}
	});
	assert!(
		!contract_accepts(
			&pool,
			"aidash_agent_bindings_is_valid",
			vec![budget_agent.clone()]
		)
		.await
	);
	// Guarded rollback (ADR 0272): reversing 0138 is refused with SQLSTATE 55000
	// once any post-0138 deferred@1 Run snapshot or 1.1.0 Agent normalization exists,
	// because pre-0138 binaries require `aidash.capability_unload` and 1.0.0 pins.
	let scratch = fixture.scratch_space("acme").await;
	let node = aidash_domain::nodes::NodeName::derived("acme").to_string();
	let thread = Uuid::new_v4();
	let post_run = Uuid::new_v4();
	let mut run_seed_tx = aidash_server::database::native::Pool::from(pool.clone())
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	aidash_server::database::lock_order::execute_fresh_row(
		&mut *run_seed_tx,
		aidash_server::database::lock_order::LockResource::Threads,
		aidash_server::database::lock_order::LockKey::Uuid(thread),
		None,
		|insert| {
			insert
				.columns(
					[
						"id",
						"tenant",
						"node",
						"title",
						"revision",
						"scratch_space_id",
						"created_by",
					]
					.map(Alias::new),
				)
				.values_panic::<_, reinhardt::query::Value>([
					thread.into(),
					"acme".into(),
					node.clone().into(),
					"Post-0138 Run".into(),
					0_i64.into(),
					scratch.into(),
					"alice".into(),
				]);
		},
	)
	.await
	.unwrap();
	let post_0138_context = json!({
		"binding_snapshot": {
			"schema_version": 1,
			"agent": {"registry_deployment": "aidash://fixture", "id": "legacy-agent", "version": "1.0.0"},
			"remote": false,
			"definitions": [{
				"identity": {"registry_deployment": "aidash://fixture", "id": "legacy-agent", "version": "1.0.0"},
				"digest": "sha256:post",
				"definition": {
					"id": "legacy-agent",
					"version": "1.0.0",
					"kind": "agent",
					"config": {"exposure": {"version": "deferred@1"}}
				}
			}],
			"bindings": [{
				"identity": {"registry_deployment": "aidash://fixture", "id": "aidash.capability_load", "version": "1.1.0"},
				"alias": "capability_load"
			}]
		}
	});
	aidash_server::database::lock_order::execute_fresh_row(
		&mut *run_seed_tx,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		aidash_server::database::lock_order::LockKey::Uuid(post_run),
		None,
		|insert| {
			insert
				.columns([
					"id",
					"tenant",
					"task_id",
					"thread_id",
					"node",
					"home_node",
					"agent_id",
					"agent_version",
					"phase",
					"control",
					"context",
					"pending",
				])
				.from_subquery(
					Query::select()
						.expr(Expr::value(post_run))
						.expr(Expr::value("acme"))
						.expr(Expr::value(Uuid::new_v4()))
						.expr(Expr::value(thread))
						.expr(Expr::value(node.as_str()))
						.expr(Expr::value("aidash://fixture"))
						.expr(Expr::value("legacy-agent"))
						.expr(Expr::value("1.0.0"))
						.expr(Expr::value("READY"))
						.expr(Expr::value("ACTIVE"))
						.expr(Expr::value(post_0138_context))
						.expr(Expr::value(json!({"state_version": 1})))
						.to_owned(),
				);
		},
	)
	.await
	.unwrap();
	run_seed_tx.commit().await.unwrap();

	// Exercise every backward/0138 guard in SQL priority order so each assertion
	// proves its own guard rather than an earlier table's refusal:
	// 1. public.registry (1.1.0 normalization, then 1.0.0 normalization missing unload)
	// 2. public.registry_requests
	// 3. public.agent_drafts (post-0138 normalization, then explicit 1.1.0 pin)
	// 4. public.generation_requests
	// 5. public.generation_policies
	// 6. public.generation_policy_history
	// 7. public.task_executions (post-0138 deferred@1 Run snapshot)
	let post_0138_norm = json!({
		"schema_version": 1,
		"registry_deployment": "aidash://fixture",
		"bindings": [{
			"origin": "required",
			"binding": {
				"kind": "tool",
				"target": {"registry_deployment": "aidash://fixture", "id": "aidash.capability_load", "version": "1.1.0"},
				"narrow": {}
			}
		}]
	});
	let mut clear_tx = aidash_server::database::scope::begin_fixture_deployment(&pool)
		.await
		.unwrap();
	sqlx::query(
		"UPDATE public.registry SET metadata = jsonb_set(metadata, '{binding_normalization}', $1) WHERE tenant = 'acme' AND id = 'legacy-agent' AND version = '1.0.0'",
	)
	.bind(post_0138_norm.clone())
	.execute(&mut *clear_tx)
	.await
	.unwrap();
	clear_tx.commit().await.unwrap();

	let refused_agent = executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap_err();
	assert!(
		refused_agent
			.to_string()
			.contains("Agent definitions pin post-0138 exposure tools without capability_unload"),
		"{refused_agent}"
	);

	// Even a deferred@1 Agent normalized with 1.0.0 describe/load pins but missing
	// `aidash.capability_unload` is incompatible with pre-0138 readers and must
	// also refuse rollback.
	let post_0138_v1_without_unload = json!({
		"schema_version": 1,
		"registry_deployment": "aidash://fixture",
		"bindings": [
			{
				"origin": "required",
				"binding": {
					"kind": "tool",
					"target": {"registry_deployment": "aidash://fixture", "id": "aidash.capability_describe", "version": "1.0.0"},
					"narrow": {}
				}
			},
			{
				"origin": "required",
				"binding": {
					"kind": "tool",
					"target": {"registry_deployment": "aidash://fixture", "id": "aidash.capability_load", "version": "1.0.0"},
					"narrow": {}
				}
			}
		]
	});
	let mut v1_tx = aidash_server::database::scope::begin_fixture_deployment(&pool)
		.await
		.unwrap();
	sqlx::query(
		"UPDATE public.registry SET metadata = jsonb_set(metadata, '{binding_normalization}', $1) WHERE tenant = 'acme' AND id = 'legacy-agent' AND version = '1.0.0'",
	)
	.bind(post_0138_v1_without_unload)
	.execute(&mut *v1_tx)
	.await
	.unwrap();
	v1_tx.commit().await.unwrap();

	let refused_v1_missing_unload = executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap_err();
	assert!(
		refused_v1_missing_unload
			.to_string()
			.contains("Agent definitions pin post-0138 exposure tools without capability_unload"),
		"{refused_v1_missing_unload}"
	);

	// Clearing public.registry exposes the registry_requests guard.
	let mut req_tx = aidash_server::database::scope::begin_fixture_deployment(&pool)
		.await
		.unwrap();
	sqlx::query(
		"UPDATE public.registry SET metadata = metadata - 'binding_normalization' WHERE tenant = 'acme' AND id = 'legacy-agent' AND version = '1.0.0'",
	)
	.execute(&mut *req_tx)
	.await
	.unwrap();
	sqlx::query(
		"UPDATE public.registry_requests SET request = jsonb_set(request, '{binding_normalization}', $1) WHERE tenant = 'acme' AND entity_id = 'req-agent'",
	)
	.bind(post_0138_norm.clone())
	.execute(&mut *req_tx)
	.await
	.unwrap();
	req_tx.commit().await.unwrap();

	let refused_request = executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap_err();
	assert!(
		refused_request
			.to_string()
			.contains("registry_requests pin post-0138 exposure tools without capability_unload"),
		"{refused_request}"
	);

	// Clearing public.registry_requests exposes the agent_drafts guard.
	let mut draft_tx = aidash_server::database::scope::begin_fixture_deployment(&pool)
		.await
		.unwrap();
	sqlx::query(
		"UPDATE public.registry_requests SET request = request - 'binding_normalization' WHERE tenant = 'acme' AND entity_id = 'req-agent'",
	)
	.execute(&mut *draft_tx)
	.await
	.unwrap();
	sqlx::query(
		"UPDATE public.agent_drafts SET entry = jsonb_set(entry, '{binding_normalization}', $1) WHERE tenant = 'acme' AND entry->>'id' = 'draft-agent'",
	)
	.bind(post_0138_norm)
	.execute(&mut *draft_tx)
	.await
	.unwrap();
	draft_tx.commit().await.unwrap();

	let refused_draft = executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap_err();
	assert!(
		refused_draft
			.to_string()
			.contains("agent_drafts pin post-0138 exposure tools without capability_unload"),
		"{refused_draft}"
	);

	// Clearing the post-0138 draft normalization still leaves draft-agent's re-pinned
	// explicit 1.1.0 binding, which backward/0138 must also refuse until removed.
	let mut reset_draft_tx = aidash_server::database::scope::begin_fixture_deployment(&pool)
		.await
		.unwrap();
	sqlx::query(
		"UPDATE public.agent_drafts SET entry = entry - 'binding_normalization' WHERE tenant = 'acme' AND entry->>'id' = 'draft-agent'",
	)
	.execute(&mut *reset_draft_tx)
	.await
	.unwrap();
	reset_draft_tx.commit().await.unwrap();

	let refused_draft_repin = executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap_err();
	assert!(
		refused_draft_repin
			.to_string()
			.contains("agent_drafts pin post-0138 exposure tools without capability_unload"),
		"{refused_draft_repin}"
	);

	// Deleting the re-pinned draft isolates generation_requests, then
	// generation_policies, then generation_policy_history, then task_executions.
	let mut del_draft_tx = aidash_server::database::scope::begin_fixture_deployment(&pool)
		.await
		.unwrap();
	sqlx::query(
		"DELETE FROM public.agent_drafts WHERE tenant = 'acme' AND entry->>'id' = 'draft-agent'",
	)
	.execute(&mut *del_draft_tx)
	.await
	.unwrap();
	del_draft_tx.commit().await.unwrap();

	let refused_gen_req = executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap_err();
	assert!(
		refused_gen_req
			.to_string()
			.contains("generation_requests pin post-0138 exposure tools without capability_unload"),
		"{refused_gen_req}"
	);

	let mut del_gen_req_tx = aidash_server::database::scope::begin_fixture_deployment(&pool)
		.await
		.unwrap();
	sqlx::query("DELETE FROM public.generation_requests WHERE tenant = 'acme' AND id = $1")
		.bind(gen_req_id)
		.execute(&mut *del_gen_req_tx)
		.await
		.unwrap();
	del_gen_req_tx.commit().await.unwrap();

	let refused_gen_policy = executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap_err();
	assert!(
		refused_gen_policy
			.to_string()
			.contains("generation_policies pin post-0138 exposure tools without capability_unload"),
		"{refused_gen_policy}"
	);

	let mut clear_gen_policy_tx = aidash_server::database::scope::begin_fixture_deployment(&pool)
		.await
		.unwrap();
	sqlx::query(
		"UPDATE public.generation_policies SET spec = '{}'::jsonb WHERE tenant = 'acme' AND id = 'legacy-gen-policy'",
	)
	.execute(&mut *clear_gen_policy_tx)
	.await
	.unwrap();
	clear_gen_policy_tx.commit().await.unwrap();

	let refused_gen_history = executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap_err();
	assert!(
		refused_gen_history.to_string().contains(
			"generation_policy_history pins post-0138 exposure tools without capability_unload"
		),
		"{refused_gen_history}"
	);

	let mut del_gen_history_tx = aidash_server::database::scope::begin_fixture_deployment(&pool)
		.await
		.unwrap();
	sqlx::query("DELETE FROM public.generation_policy_history WHERE tenant = 'acme' AND policy_id = 'legacy-gen-policy'")
		.execute(&mut *del_gen_history_tx)
		.await
		.unwrap();
	sqlx::query(
		"DELETE FROM public.generation_policies WHERE tenant = 'acme' AND id = 'legacy-gen-policy'",
	)
	.execute(&mut *del_gen_history_tx)
	.await
	.unwrap();
	del_gen_history_tx.commit().await.unwrap();

	// With every earlier table clear, only the post-0138 deferred@1 Run remains.
	let refused_run = executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap_err();
	assert!(
		refused_run
			.to_string()
			.contains("Runs pin post-0138 deferred@1 snapshots without capability_unload"),
		"{refused_run}"
	);

	// Clear the last post-upgrade admission before testing native row drift.
	let mut delete_tx = aidash_server::database::native::Pool::from(pool.clone())
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	let deleted = aidash_server::database::lock_order::execute_delete_for(
		&mut *delete_tx,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(post_run)],
		true,
		|delete| {
			delete.and_where(Expr::col("id").eq(Expr::value(post_run)));
		},
	)
	.await
	.unwrap();
	assert_eq!(deleted, 1);
	delete_tx.commit().await.unwrap();

	// Replacing an existing native definition must never let rollback
	// overwrite its new instructions with the archived version.
	let mut tx = aidash_server::database::scope::begin_fixture_deployment(&pool)
		.await
		.unwrap();
	sqlx::query(
		"UPDATE public.registry SET metadata = jsonb_set(metadata, '{config,instructions}', to_jsonb('Changed'::text)) WHERE tenant = 'acme' AND id = 'legacy-agent' AND version = '1.0.0'",
	).execute(&mut *tx).await.unwrap();
	tx.commit().await.unwrap();
	let changed = executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap_err();
	assert!(
		changed
			.to_string()
			.contains("native Agent changed since migration"),
		"{changed}"
	);
	let mut tx = aidash_server::database::scope::begin_fixture_deployment(&pool)
		.await
		.unwrap();
	let preserved: String = sqlx::query_scalar(
		"SELECT metadata #>> '{config,instructions}' FROM public.registry WHERE tenant = 'acme' AND id = 'legacy-agent' AND version = '1.0.0'",
	).fetch_one(&mut *tx).await.unwrap();
	assert_eq!(preserved, "Changed");
	sqlx::query(
		"UPDATE public.registry SET metadata = jsonb_set(metadata, '{config,instructions}', pre_0138_metadata #> '{config,instructions}') WHERE tenant = 'acme' AND id = 'legacy-agent' AND version = '1.0.0'",
	).execute(&mut *tx).await.unwrap();
	tx.commit().await.unwrap();
	executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap();
	assert!(
		contract_accepts(
			&pool,
			"aidash_agent_bindings_is_valid",
			vec![budget_agent.clone()]
		)
		.await
	);
	executor
		.apply_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap();
	let mut tx = aidash_server::database::scope::begin_fixture_deployment(&pool)
		.await
		.unwrap();
	let reapplied: Value = sqlx::query_scalar(
		"SELECT pre_0138_metadata FROM public.registry WHERE id = 'legacy-agent'",
	)
	.fetch_one(&mut *tx)
	.await
	.unwrap();
	assert_eq!(reapplied, retained);
	tx.commit().await.unwrap();
	assert!(!contract_accepts(&pool, "aidash_agent_bindings_is_valid", vec![budget_agent]).await);
}

#[rstest]
#[tokio::test]
async fn retiring_exposure_budgets_preserves_keyed_registration_idempotency_replay(
	#[future] fresh_database: MigrationFixture,
) {
	let fixture = fresh_database.await;
	let directory = fixture.directory.path();
	let db = postgres::prepare_database(
		&fixture.url,
		"exposure_0138_replay",
		postgres::PgroongaRecovery::Off,
	)
	.await;
	let pre = deployment_command_excluding(
		&db.owner_url,
		directory,
		&[
			("registry", "0138_retire_exposure_budgets_and_unload"),
			("registry", "0139_prompt_cache_ttl"),
		],
	)
	.arg("migrate")
	.output()
	.await
	.unwrap();
	assert!(
		pre.status.success(),
		"{}",
		String::from_utf8_lossy(&pre.stderr)
	);

	let owner_pool = PgPool::connect(&db.owner_url).await.unwrap();
	let deployment = "aidash://manage-fixture";
	let node = aidash_domain::nodes::NodeName::derived("acme").to_string();
	let file_read_version =
		aidash_domain::registry::bindings::QualifiedRef::builtin(deployment, "file_read").version;

	// Build an exact pre-0138 binding_normalization pinning 1.0.0 exposure tools
	// including a single Required `aidash.capability_unload@1.0.0` (deduplicating
	// any explicit unload binding just as the pre-0138 normalizer did).
	let pre_0138_normalization = |config: &Value| -> Value {
		let parsed =
			aidash_domain::registry::bindings::AgentBindings::from_stored(config.clone()).unwrap();
		let mut bindings = parsed.normalize(deployment).unwrap();
		bindings.retain(|item| item.binding.target.id != "aidash.capability_unload");
		for item in &mut bindings {
			if matches!(
				item.binding.target.id.as_str(),
				"aidash.capability_describe" | "aidash.capability_load"
			) {
				item.binding.target.version = "1.0.0".into();
			}
		}
		let load_index = bindings
			.iter()
			.position(|item| item.binding.target.id == "aidash.capability_load")
			.unwrap();
		bindings.insert(
			load_index + 1,
			aidash_domain::registry::bindings::NormalizedBinding {
				binding: aidash_domain::registry::bindings::Binding::tool(
					aidash_domain::registry::bindings::QualifiedRef {
						registry_deployment: deployment.into(),
						id: "aidash.capability_unload".into(),
						version: "1.0.0".into(),
					},
				),
				origin: aidash_domain::registry::bindings::BindingOrigin::Required,
			},
		);
		assert_eq!(
			bindings
				.iter()
				.filter(|item| item.binding.target.id == "aidash.capability_unload")
				.count(),
			1,
			"pre-0138 normalizer records capability_unload exactly once"
		);
		serde_json::to_value(aidash_domain::registry::bindings::AgentNormalization {
			schema_version: aidash_domain::registry::bindings::BINDING_SCHEMA,
			registry_deployment: deployment.into(),
			bindings,
		})
		.unwrap()
	};

	let model_entry = |id: &str| {
		json!({
			"id": id,
			"version": "1.0.0",
			"kind": "model",
			"name": {"en": id},
			"description": {"en": "Replay fixture model"},
			"schema": {},
			"config": {
				"provider": "openai_compatible",
				"model_id": id,
				"endpoint": "http://127.0.0.1:9/v1",
				"context_window": 128000,
				"provider_max_output_tokens": 4096,
				"modalities": ["text"],
				"cost": {}
			}
		})
	};

	// Case A: pre-0138 deferred Agent with retired budget keys and explicit capability_unload
	// binding; migration 0138 rewrites it and strips binding_normalization.
	let migrated_config_pre = json!({
		"model": {"id": "fixture-model", "version": "1.0.0"},
		"instructions": "Coordinate the team cleanly.",
		"exposure": {
			"version": "deferred@1",
			"metadata_bytes": 4096,
			"schema_bytes": 16384,
			"skill_bytes": 32768
		},
		"bindings": [
			{
				"kind": "tool",
				"target": {"registry_deployment": deployment, "id": "aidash.capability_unload", "version": "1.0.0"},
				"alias": "capability_unload",
				"narrow": {}
			},
			{
				"kind": "tool",
				"target": {"registry_deployment": deployment, "id": "aidash.file_read", "version": file_read_version},
				"alias": "file_read",
				"narrow": {}
			}
		]
	});
	let migrated_agent_pre = serde_json::to_value(
		serde_json::from_value::<aidash_domain::registry::Entry>(json!({
			"id": "migrated-agent",
			"version": "1.0.0",
			"kind": "agent",
			"name": {"en": "Migrated deferred agent"},
			"description": {"en": "Pre-0138 keyed registration rewritten by 0138"},
			"schema": {},
			"binding_normalization": pre_0138_normalization(&migrated_config_pre),
			"config": migrated_config_pre
		}))
		.unwrap(),
	)
	.unwrap();

	// Case B: pre-0138 deferred Agent with no budget keys or explicit unload binding,
	// whose saved binding_normalization still pinned retired `aidash.capability_unload`;
	// migration 0138 clears the stale normalization so fresh Runs bind 1.1.0 without unload
	// while active/waiting Run digests still align via `as_pinned` and keyed retries replay.
	let unmodified_config = json!({
		"model": {"id": "fixture-model", "version": "1.0.0"},
		"instructions": "Keep existing pins across upgrade.",
		"exposure": {"version": "deferred@1"}
	});
	let unmodified_norm = pre_0138_normalization(&unmodified_config);
	let unmodified_agent_pre = serde_json::to_value(
		serde_json::from_value::<aidash_domain::registry::Entry>(json!({
			"id": "unmodified-agent",
			"version": "1.0.0",
			"kind": "agent",
			"name": {"en": "Unmodified deferred agent"},
			"description": {"en": "Pre-0138 keyed registration whose stale unload normalization is cleared by 0138"},
			"schema": {},
			"binding_normalization": unmodified_norm.clone(),
			"config": unmodified_config
		}))
		.unwrap(),
	)
	.unwrap();

	// Case C: pre-0138 Workbench draft explicitly pinning 1.0.0 exposure tools;
	// migration 0138 re-pins it to 1.1.0 so Workbench publication succeeds under
	// post-0138 strict registration validation.
	let pre_0138_draft = json!({
		"id": "published-draft-agent",
		"version": "1.0.0",
		"kind": "agent",
		"name": {"en": "Migrated draft agent"},
		"description": {"en": "Pre-0138 draft pinning 1.0.0 exposure tools"},
		"schema": {},
		"config": {
			"model": {"id": "fixture-model", "version": "1.0.0"},
			"instructions": "Publish after migration.",
			"exposure": {"version": "deferred@1", "schema_bytes": 8192},
			"bindings": [
				{
					"kind": "tool",
					"target": {"registry_deployment": deployment, "id": "aidash.capability_describe", "version": "1.0.0"},
					"narrow": {}
				},
				{
					"kind": "tool",
					"target": {"registry_deployment": deployment, "id": "aidash.capability_load", "version": "1.0.0"},
					"narrow": {}
				},
				{
					"kind": "tool",
					"target": {"registry_deployment": deployment, "id": "aidash.capability_unload", "version": "1.0.0"},
					"narrow": {}
				}
			]
		}
	});

	let key_migrated = Uuid::new_v4();
	let key_unmodified = Uuid::new_v4();
	let mut seed_tx = aidash_server::database::scope::begin_fixture_deployment(&owner_pool)
		.await
		.unwrap();
	sqlx::query("INSERT INTO tenants (name,label,created_at,created_by_kind) VALUES ('acme','Acme',now(),'deployment_administrator') ON CONFLICT DO NOTHING")
		.execute(&mut *seed_tx)
		.await
		.unwrap();
	sqlx::query("INSERT INTO node_names (name,tenant,created_at) VALUES ($1,'acme',now())")
		.bind(&node)
		.execute(&mut *seed_tx)
		.await
		.unwrap();
	sqlx::query("INSERT INTO nodes (name,tenant,label,is_default,created_at,created_by_kind) VALUES ($1,'acme','Default',true,now(),'deployment_administrator')")
		.bind(&node)
		.execute(&mut *seed_tx)
		.await
		.unwrap();
	let bundle = json!({
		"tenant": "acme",
		"subjects": {"alice": {"kind": "user"}},
		"policies": [{
			"id": "allow-all",
			"effect": "allow",
			"subjects": {"any": true},
			"actions": ["*"],
			"resources": {"kinds": ["*"]}
		}]
	});
	sqlx::query(
		"INSERT INTO authorization_bundles (tenant,revision,document) VALUES ('acme',1,$1)",
	)
	.bind(&bundle)
	.execute(&mut *seed_tx)
	.await
	.unwrap();
	sqlx::query("INSERT INTO authorization_revisions (tenant,revision,document,actor) VALUES ('acme',1,$1,'fixture')")
		.bind(&bundle)
		.execute(&mut *seed_tx)
		.await
		.unwrap();
	for id in ["fixture-model", "fixture-model-alt"] {
		sqlx::query("INSERT INTO public.registry (tenant,id,version,kind,metadata) VALUES ('acme',$1,'1.0.0','model',$2)")
			.bind(id)
			.bind(model_entry(id))
			.execute(&mut *seed_tx)
			.await
			.unwrap();
	}
	for (id, key, entry) in [
		("migrated-agent", key_migrated, &migrated_agent_pre),
		("unmodified-agent", key_unmodified, &unmodified_agent_pre),
	] {
		sqlx::query("INSERT INTO public.registry (tenant,id,version,kind,metadata) VALUES ('acme',$1,'1.0.0','agent',$2)")
			.bind(id)
			.bind(entry)
			.execute(&mut *seed_tx)
			.await
			.unwrap();
		sqlx::query("INSERT INTO public.registry_requests (tenant,principal,key,request,entity_id) VALUES ('acme','alice',$1,$2,$3)")
			.bind(key)
			.bind(entry)
			.bind(id)
			.execute(&mut *seed_tx)
			.await
			.unwrap();
	}
	sqlx::query("INSERT INTO public.agent_drafts (id,tenant,owner,managed_id,entry,documents) VALUES ($1,'acme','alice','published-draft',$2,'[]'::jsonb)")
		.bind(Uuid::new_v4())
		.bind(&pre_0138_draft)
		.execute(&mut *seed_tx)
		.await
		.unwrap();
	seed_tx.commit().await.unwrap();

	// Apply migration 0138 on the real PostgreSQL database.
	let post = deployment_command(&db.owner_url, directory)
		.arg("migrate")
		.output()
		.await
		.unwrap();
	assert!(
		post.status.success(),
		"{}",
		String::from_utf8_lossy(&post.stderr)
	);

	// Confirm 0138 cleared stale pre-0138 unload binding_normalization on BOTH
	// migrated-agent and unmodified-agent, while preserving unmodified-agent's
	// pre-0138 Run digest via `as_pinned` and re-pinning the Workbench draft to 1.1.0.
	let mut check_tx = aidash_server::database::scope::begin_fixture_deployment(&owner_pool)
		.await
		.unwrap();
	let migrated_stored: Value = sqlx::query_scalar(
		"SELECT metadata FROM public.registry WHERE tenant = 'acme' AND id = 'migrated-agent' AND version = '1.0.0'",
	)
	.fetch_one(&mut *check_tx)
	.await
	.unwrap();
	let unmodified_stored: Value = sqlx::query_scalar(
		"SELECT metadata FROM public.registry WHERE tenant = 'acme' AND id = 'unmodified-agent' AND version = '1.0.0'",
	)
	.fetch_one(&mut *check_tx)
	.await
	.unwrap();
	let migrated_draft_stored: Value = sqlx::query_scalar(
		"SELECT entry FROM public.agent_drafts WHERE tenant = 'acme' AND managed_id = 'published-draft'",
	)
	.fetch_one(&mut *check_tx)
	.await
	.unwrap();
	check_tx.commit().await.unwrap();
	assert!(migrated_stored.get("binding_normalization").is_none());
	assert!(
		unmodified_stored.get("binding_normalization").is_none(),
		"stale pre-0138 normalization pinning capability_unload must be cleared even when config is unchanged"
	);
	let unmodified_saved_entry: aidash_domain::registry::Entry =
		serde_json::from_value(unmodified_agent_pre.clone()).unwrap();
	let unmodified_migrated_entry: aidash_domain::registry::Entry =
		serde_json::from_value(unmodified_stored.clone()).unwrap();
	assert_eq!(
		aidash_domain::registry::bindings::memory_defaults::as_pinned(
			unmodified_migrated_entry.clone(),
			&unmodified_saved_entry,
		),
		unmodified_saved_entry,
		"active/waiting pre-0138 Runs on unchanged-config deferred Agents must keep matching pinned digests"
	);
	let fresh_unmodified_bindings = unmodified_migrated_entry
		.normalized_bindings(deployment)
		.unwrap();
	assert!(
		fresh_unmodified_bindings
			.iter()
			.all(|item| item.binding.target.id != "aidash.capability_unload")
	);
	assert!(fresh_unmodified_bindings.iter().any(|item| {
		item.binding.target.id == "aidash.capability_load" && item.binding.target.version == "1.1.0"
	}));

	// Boot the upgraded server against the migrated database and replay through POST /api/registry.
	let mut settings = settings::settings_for(&db.server_url);
	settings.deployment.id = deployment.into();
	let context = std::sync::Arc::new(reinhardt::test::fixtures::injection_context::default());
	let runtime = aidash_server::bootstrap::initialize(
		&context,
		&settings,
		BackendConnection::connect_postgres_with_pool_size(&db.server_url, Some(8))
			.await
			.unwrap(),
	)
	.await
	.unwrap();
	runtime
		.registry
		.seed(&aidash_domain::tenancy::TenantName::new("acme").unwrap())
		.await
		.unwrap();
	context.set_singleton(runtime.clone());
	let auth = aidash_server::authorization::Authorization {
		pool: runtime.store.pool.clone(),
	};
	let alice = auth
		.issue_credential("acme", "alice", 3600, "operator")
		.await
		.unwrap();
	let api = reinhardt::test::fixtures::server::test_server_guard(
		aidash_server::routes()
			.with_di_context(context.clone())
			.into_server(),
	)
	.await;
	let client = reqwest::Client::new();
	let register = |key: Uuid, body: &Value| {
		client
			.post(format!("{}/api/registry", api.url.trim_end_matches('/')))
			.bearer_auth(&alice.token)
			.header("idempotency-key", key.to_string())
			.json(body)
			.send()
	};

	// Replay Case A1: exact byte-identical pre-0138 client retransmission (carrying
	// retired budget keys and explicit capability_unload binding) after a lost ACK.
	let mut exact_old_retransmit = migrated_agent_pre.clone();
	exact_old_retransmit
		.as_object_mut()
		.unwrap()
		.remove("binding_normalization");
	let replay_a_exact = register(key_migrated, &exact_old_retransmit).await.unwrap();
	assert_eq!(replay_a_exact.status().as_u16(), 200);
	let replay_a_exact_body: Value = replay_a_exact.json().await.unwrap();
	assert_eq!(replay_a_exact_body["id"], "migrated-agent");
	assert_eq!(replay_a_exact_body["version"], "1.0.0");

	// The exact same pre-0138 payload under a NEW idempotency key must still be
	// strictly refused (no cross-key relaxation of new admissions).
	let mut new_key_old_payload = exact_old_retransmit.clone();
	new_key_old_payload["id"] = json!("rejected-new-agent");
	assert_eq!(
		register(Uuid::new_v4(), &new_key_old_payload)
			.await
			.unwrap()
			.status()
			.as_u16(),
		400
	);

	// Fresh Agents explicitly pinning retired 1.0.0 exposure tool declarations
	// (which still advertise retired budgets/unload) must also be rejected.
	let fresh_v1_exposure = json!({
		"id": "rejected-v1-exposure-agent",
		"version": "1.0.0",
		"kind": "agent",
		"name": {"en": "Rejected v1 exposure agent"},
		"description": {"en": "Fresh registration pinning retired 1.0.0 exposure tools"},
		"schema": {},
		"config": {
			"model": {"id": "fixture-model", "version": "1.0.0"},
			"instructions": "Assist.",
			"exposure": {"version": "deferred@1"},
			"bindings": [
				{
					"kind": "tool",
					"target": {"registry_deployment": deployment, "id": "aidash.capability_describe", "version": "1.0.0"},
					"narrow": {}
				},
				{
					"kind": "tool",
					"target": {"registry_deployment": deployment, "id": "aidash.capability_load", "version": "1.0.0"},
					"narrow": {}
				}
			]
		}
	});
	assert_eq!(
		register(Uuid::new_v4(), &fresh_v1_exposure)
			.await
			.unwrap()
			.status()
			.as_u16(),
		400
	);

	// Replay Case A2: documented canonical post-0138 stripped config, same key, and exact ID/version.
	let stripped_migrated = json!({
		"id": "migrated-agent",
		"version": "1.0.0",
		"kind": "agent",
		"name": {"en": "Migrated deferred agent"},
		"description": {"en": "Pre-0138 keyed registration rewritten by 0138"},
		"schema": {},
		"config": {
			"model": {"id": "fixture-model", "version": "1.0.0"},
			"instructions": "Coordinate the team cleanly.",
			"exposure": {"version": "deferred@1"},
			"bindings": [{
				"kind": "tool",
				"target": {"registry_deployment": deployment, "id": "aidash.file_read", "version": file_read_version},
				"alias": "file_read",
				"narrow": {}
			}]
		}
	});
	let replay_a = register(key_migrated, &stripped_migrated).await.unwrap();
	assert_eq!(replay_a.status().as_u16(), 200);
	let replay_a_body: Value = replay_a.json().await.unwrap();
	assert_eq!(replay_a_body["id"], "migrated-agent");
	assert_eq!(replay_a_body["version"], "1.0.0");

	// Reusing the same key with an altered model or goal (instructions) must conflict.
	let mut altered_model = stripped_migrated.clone();
	altered_model["config"]["model"] = json!({"id": "fixture-model-alt", "version": "1.0.0"});
	assert_eq!(
		register(key_migrated, &altered_model)
			.await
			.unwrap()
			.status()
			.as_u16(),
		409
	);
	let mut altered_goal = stripped_migrated.clone();
	altered_goal["config"]["instructions"] = json!("Altered goal.");
	assert_eq!(
		register(key_migrated, &altered_goal)
			.await
			.unwrap()
			.status()
			.as_u16(),
		409
	);

	// Replay Case B (unchanged-config pre-0138 deferred Agent whose stale unload
	// normalization was cleared by 0138).
	let replay_b_input = json!({
		"id": "unmodified-agent",
		"version": "1.0.0",
		"kind": "agent",
		"name": {"en": "Unmodified deferred agent"},
		"description": {"en": "Pre-0138 keyed registration whose stale unload normalization is cleared by 0138"},
		"schema": {},
		"config": unmodified_config
	});
	let replay_b = register(key_unmodified, &replay_b_input).await.unwrap();
	assert_eq!(replay_b.status().as_u16(), 200);
	let replay_b_body: Value = replay_b.json().await.unwrap();
	assert_eq!(replay_b_body["id"], "unmodified-agent");
	assert_eq!(replay_b_body["version"], "1.0.0");
	assert_eq!(
		replay_b_body.get("binding_normalization"),
		None,
		"replay must return the migrated stored definition with stale unload normalization cleared"
	);

	let mut altered_b_goal = replay_b_input.clone();
	altered_b_goal["config"]["instructions"] = json!("Changed unmodified goal.");
	assert_eq!(
		register(key_unmodified, &altered_b_goal)
			.await
			.unwrap()
			.status()
			.as_u16(),
		409
	);

	// Neither replay may create a duplicate registry row or emit a new registry.registered event.
	let mut verify_tx = aidash_server::database::scope::begin_fixture_deployment(&owner_pool)
		.await
		.unwrap();
	let agent_rows: i64 = sqlx::query_scalar(
		"SELECT count(*) FROM public.registry WHERE tenant = 'acme' AND id IN ('migrated-agent', 'unmodified-agent')",
	)
	.fetch_one(&mut *verify_tx)
	.await
	.unwrap();
	let migrated_after: Value = sqlx::query_scalar(
		"SELECT metadata FROM public.registry WHERE tenant = 'acme' AND id = 'migrated-agent' AND version = '1.0.0'",
	)
	.fetch_one(&mut *verify_tx)
	.await
	.unwrap();
	let unmodified_after: Value = sqlx::query_scalar(
		"SELECT metadata FROM public.registry WHERE tenant = 'acme' AND id = 'unmodified-agent' AND version = '1.0.0'",
	)
	.fetch_one(&mut *verify_tx)
	.await
	.unwrap();
	verify_tx.commit().await.unwrap();
	assert_eq!(agent_rows, 2);
	assert_eq!(migrated_after, migrated_stored);
	assert_eq!(unmodified_after, unmodified_stored);
	assert_eq!(
		runtime
			.store
			.events(&aidash_application::tenancy::TEST_FIXTURE, 0, None, 100)
			.await
			.unwrap()
			.iter()
			.filter(|event| event.kind == "registry.registered")
			.count(),
		0
	);

	// Publishing the migrated pre-0138 Workbench draft succeeds under strict
	// post-0138 registration validation with 1.1.0 exposure declarations.
	let publish_draft = register(Uuid::new_v4(), &migrated_draft_stored)
		.await
		.unwrap();
	assert_eq!(
		publish_draft.status().as_u16(),
		200,
		"migrated pre-0138 draft carrying re-pinned 1.1.0 exposure tools must publish cleanly"
	);
	let published_body: Value = publish_draft.json().await.unwrap();
	assert_eq!(published_body["id"], "published-draft-agent");
	let published_norm = published_body["binding_normalization"]["bindings"]
		.as_array()
		.unwrap();
	assert!(published_norm.iter().any(|item| {
		item["binding"]["target"]["id"] == "aidash.capability_describe"
			&& item["binding"]["target"]["version"] == "1.1.0"
	}));
	assert!(published_norm.iter().any(|item| {
		item["binding"]["target"]["id"] == "aidash.capability_load"
			&& item["binding"]["target"]["version"] == "1.1.0"
	}));
	assert!(
		published_norm
			.iter()
			.all(|item| item["binding"]["target"]["id"] != "aidash.capability_unload")
	);
}

#[rstest]
#[tokio::test]
async fn deferred_exposure_rollback_is_refused_while_an_agent_uses_exposure(
	#[future] fresh_database: MigrationFixture,
) {
	use aidash_server::apps::registry::{models::Definition, services::states::DefinitionKind};
	// Arrange
	let fixture = fresh_database.await;
	fixture.migrate_before_tenant_registry().await;
	fixture.tenant_root("acme").await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let deferred = json!({"schema_version":1,"model":{"id":"exposure-model","version":"1.0.0"},
		"instructions":"Assist.","exposure":{"version":"deferred@1"}});
	let migrations =
		FilesystemSource::new(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"))
			.all_migrations()
			.await
			.unwrap();
	let registry = |name: &str| {
		migrations
			.iter()
			.find(|m| m.app_label == "registry" && m.name == name)
			.cloned()
			.unwrap()
	};
	let migration = registry("0019_deferred_exposure");
	// The later 0021_tool_parallelism migration rewrites the same contracts.
	let later = registry("0021_tool_parallelism");
	let mut executor =
		reinhardt::db::migrations::DatabaseMigrationExecutor::new(fixture.connection.clone());
	// Act / Assert: without exposure data the reverse restores the 0018 contract.
	executor
		.rollback_migrations(std::slice::from_ref(&later))
		.await
		.unwrap();
	executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap();
	assert!(
		!contract_accepts(
			&pool,
			"aidash_agent_bindings_is_valid",
			vec![deferred.clone()]
		)
		.await
	);
	executor
		.apply_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap();
	executor
		.apply_migrations(std::slice::from_ref(&later))
		.await
		.unwrap();
	assert!(
		contract_accepts(
			&pool,
			"aidash_agent_bindings_is_valid",
			vec![deferred.clone()]
		)
		.await
	);
	// Arrange: register an Agent with a deferred Exposure policy.
	let lease = DatabaseConnectionLease::register(fixture.connection.clone()).unwrap();
	let mut connection = lease.handle();
	let model = json!({"id":"exposure-model","version":"1.0.0","kind":"model",
		"name":{"en":"Exposure fixture"},"description":{"en":"Migration test"},
		"config":{"provider":"openrouter","model_id":"anthropic/model",
			"endpoint":"http://127.0.0.1:1/v1","context_window":32768,"max_output_tokens":4096,
			"modalities":["text"],"cost":{},
			"projection_versions":["legacy","ordered"],"cache_mode":"none"}});
	let agent = json!({"id":"exposure-agent","version":"1.0.0","kind":"agent",
		"name":{"en":"Exposure agent"},"description":{"en":"Migration test"},
		"config":deferred.clone()});
	for (id, kind, metadata) in [
		("exposure-model", DefinitionKind::Model, model),
		("exposure-agent", DefinitionKind::Agent, agent),
	] {
		let definition = Definition::build()
			.tenant("acme")
			.id(id)
			.version("1.0.0")
			.kind(kind)
			.metadata(metadata.into())
			.finish();
		Definition::objects()
			.create_with_conn(&mut connection, &definition)
			.await
			.unwrap();
	}
	// Act
	executor
		.rollback_migrations(std::slice::from_ref(&later))
		.await
		.unwrap();
	let error = executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap_err();
	// Assert: the guard refuses before any contract is restored.
	assert!(
		error
			.to_string()
			.contains("registry 0019_deferred_exposure cannot be reversed: 1 Definitions"),
		"{error}"
	);
	assert!(contract_accepts(&pool, "aidash_agent_bindings_is_valid", vec![deferred]).await);
}

/// PostgreSQL owns immutable grace deadlines and one open deletion per Node;
/// a restored deletion remains historical and does not block a later deletion.
#[rstest]
#[tokio::test]
async fn node_deletion_history_preserves_deadlines_and_permanent_ownership(
	#[future] fresh_database: MigrationFixture,
) {
	let fixture = fresh_database.await;
	// This owner contract concerns the applied schema; command-process launch
	// remains covered separately by the existing migration lifecycle tests.
	aidash_server::bootstrap::migrations::run(&migration_context(&fixture.url))
		.await
		.unwrap();
	fixture.tenant_root("acme").await;
	fixture.tenant_root("sibling").await;
	let pool = PgPool::connect(&fixture.url).await.unwrap();
	// Grace is elapsed UTC time even when the connection crosses a local DST
	// change. A one-day deadline remains exactly 24 hours, rather than 25.
	let mut session = pool.acquire().await.unwrap();
	sqlx::query("SET TIME ZONE 'America/New_York'")
		.execute(&mut *session)
		.await
		.unwrap();
	let exact_day = sqlx::query("INSERT INTO node_deletions (id,tenant,node,deleted_at,deleted_by_kind,purge_after,purge_failures) VALUES ($1,'sibling',$2,'2026-11-01 00:00:00+00','deployment_administrator','2026-11-02 00:00:00+00',0)")
        .bind(Uuid::new_v4()).bind(aidash_domain::nodes::NodeName::derived("sibling").to_string()).execute(&mut *session).await;
	assert!(
		exact_day.is_ok(),
		"one elapsed UTC day must fit in any session timezone: {exact_day:?}"
	);
	drop(session);
	let node = aidash_domain::nodes::NodeName::derived("acme").to_string();
	let insert = "INSERT INTO node_deletions (id,tenant,node,deleted_at,deleted_by_kind,purge_after,purge_failures) VALUES ($1,$2,$3,CURRENT_TIMESTAMP,'deployment_administrator',CURRENT_TIMESTAMP + INTERVAL '30 days',0)";
	let first = Uuid::new_v4();
	sqlx::query(insert)
		.bind(first)
		.bind("acme")
		.bind(&node)
		.execute(&pool)
		.await
		.unwrap();
	assert!(
		sqlx::query(insert)
			.bind(Uuid::new_v4())
			.bind("acme")
			.bind(&node)
			.execute(&pool)
			.await
			.is_err(),
		"one unresolved deletion per Node"
	);
	assert!(
		sqlx::query(insert)
			.bind(Uuid::new_v4())
			.bind("sibling")
			.bind(&node)
			.execute(&pool)
			.await
			.is_err(),
		"a Tenant must own the permanent Node name"
	);
	assert!(
		sqlx::query(
			"UPDATE node_deletions SET purge_after=purge_after + INTERVAL '1 day' WHERE id=$1"
		)
		.bind(first)
		.execute(&pool)
		.await
		.is_err(),
		"progress cannot extend the fixed grace period"
	);
	sqlx::query("UPDATE node_deletions SET restored_at=CURRENT_TIMESTAMP, restored_by_kind='deployment_administrator' WHERE id=$1").bind(first).execute(&pool).await.unwrap();
	sqlx::query(insert)
		.bind(Uuid::new_v4())
		.bind("acme")
		.bind(&node)
		.execute(&pool)
		.await
		.unwrap();
	purge_fixture_node(&pool, "acme", &node).await;
	let retained: i64 =
		sqlx::query_scalar("SELECT count(*) FROM node_deletions WHERE tenant='acme' AND node=$1")
			.bind(&node)
			.fetch_one(&pool)
			.await
			.unwrap();
	assert_eq!(retained, 2, "purging a Node preserves its deletion history");
	let names: i64 =
		sqlx::query_scalar("SELECT count(*) FROM node_names WHERE tenant='acme' AND name=$1")
			.bind(&node)
			.fetch_one(&pool)
			.await
			.unwrap();
	assert_eq!(names, 1, "the name claim is permanent");
	pool.close().await;
}

/// The new schema must roundtrip independently of process-launch behavior,
/// and the recorded logical fields must match the registered production model.
#[rstest]
#[tokio::test]
async fn node_deletion_schema_roundtrips_with_registered_model_state(
	#[future] fresh_database: MigrationFixture,
) {
	use aidash_server::apps::identity::models::NodeDeletion;
	use reinhardt::db::migrations::{ProjectState, executor::DatabaseMigrationExecutor};

	let fixture = fresh_database.await;
	let source =
		FilesystemSource::new(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"));
	let migrations = source.all_migrations().await.unwrap();
	let mut executor = DatabaseMigrationExecutor::new(fixture.connection.clone())
		.with_migration_history(migrations.clone());
	executor.apply_migrations(&migrations).await.unwrap();
	let before = recorded_keys(&fixture.connection).await;
	let roots: Vec<_> = migrations
		.iter()
		.filter(|migration| {
			migration.app_label == "identity"
				&& matches!(
					migration.name.as_str(),
					"0055_node_deletions"
						| "0056_node_deletions_state"
						| "0057_node_deletions_row_level_security"
						| "0058_node_administration_target"
						| "0059_node_administration_target_state"
				)
		})
		.cloned()
		.collect();
	assert_eq!(roots.len(), 5);
	// Roll back every dependent migration first, including cancellation jobs
	// whose composite foreign key retains the original deletion fact. This
	// closure also covers later migrations extending these owners.
	let mut selected: BTreeSet<_> = roots
		.iter()
		.map(|migration| (migration.app_label.clone(), migration.name.clone()))
		.collect();
	loop {
		let descendants: Vec<_> = migrations
			.iter()
			.filter(|migration| {
				!selected.contains(&(migration.app_label.clone(), migration.name.clone()))
					&& migration
						.dependencies
						.iter()
						.any(|key| selected.contains(key))
			})
			.map(|migration| (migration.app_label.clone(), migration.name.clone()))
			.collect();
		if descendants.is_empty() {
			break;
		}
		selected.extend(descendants);
	}
	let mut ordered = reinhardt::db::migrations::MigrationPlan::new();
	ordered.migrations = migrations.clone();
	ordered.sort().unwrap();
	let node_migrations: Vec<_> = ordered
		.migrations
		.into_iter()
		.filter(|migration| {
			selected.contains(&(migration.app_label.clone(), migration.name.clone()))
		})
		.collect();

	let logical = build_state_from_files(&source).await.unwrap();
	let registered = ProjectState::from_global_registry();
	let table = NodeDeletion::table_name();
	// Model metadata also carries Rust identifier hints. Compare the same
	// canonical column definitions that Reinhardt uses for schema detection.
	let columns = |model: &reinhardt::db::migrations::ModelState| {
		model
			.fields
			.iter()
			.map(|(name, field)| {
				(
					name.clone(),
					reinhardt::db::migrations::ColumnDefinition::from_field_state(name, field),
				)
			})
			.collect::<BTreeMap<_, _>>()
	};
	for table in [
		table,
		"dashboard_administration_history",
		"node_cancellation_jobs",
		"authorization_remote_admissions",
		"authorization_remote_terminal_receipts",
	] {
		assert_eq!(
			columns(logical.find_model_by_table(table).unwrap()),
			columns(registered.find_model_by_table(table).unwrap()),
			"generated logical migration state must match the production ORM schema for {table}"
		);
	}
	let pool = fixture.connection.clone().into_postgres().unwrap();
	for pass in 0..2 {
		let job_tenant: (String, String, String, String) = sqlx::query_as(
			"SELECT confrelid::regclass::text,pg_get_constraintdef(oid),confdeltype::text,confupdtype::text FROM pg_constraint WHERE conrelid='public.node_cancellation_jobs'::regclass AND conname='node_cancellation_jobs_tenant_fkey'",
		)
		.fetch_one(&pool).await.unwrap();
		assert_eq!(
			job_tenant,
			(
				"tenants".into(),
				"FOREIGN KEY (tenant) REFERENCES tenants(name)".into(),
				"a".into(),
				"a".into(),
			),
			"direct Tenant ownership and NoAction survive reapplication"
		);
		for protected in ["node_deletions", "authorization_remote_terminal_receipts"] {
			let policy: (bool, bool) = sqlx::query_as(
				"SELECT relrowsecurity,relforcerowsecurity FROM pg_class WHERE oid=to_regclass($1)",
			)
			.bind(format!("public.{protected}"))
			.fetch_one(&pool)
			.await
			.unwrap();
			assert_eq!(
				policy,
				(true, true),
				"Tenant RLS survives reapplication for {protected}"
			);
		}
		let owner:String=sqlx::query_scalar("SELECT confrelid::regclass::text FROM pg_constraint WHERE conrelid='public.authorization_remote_terminal_receipts'::regclass AND conname='remote_terminal_receipts_owner_fkey'")
            .fetch_one(&pool).await.unwrap();
		assert_eq!(owner, "node_names");
		let atomic:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_trigger WHERE tgrelid='public.authorization_remote_terminal_receipts'::regclass AND tgname='atomic_write_guard' AND NOT tgisinternal)")
            .fetch_one(&pool).await.unwrap();
		assert!(atomic);
		let node_nullable: String = sqlx::query_scalar("SELECT is_nullable FROM information_schema.columns WHERE table_schema='public' AND table_name='node_deletions' AND column_name='node'")
            .fetch_one(&pool).await.unwrap();
		assert_eq!(node_nullable, "NO");
		let identity: (String, String) = sqlx::query_as("SELECT data_type,is_nullable FROM information_schema.columns WHERE table_schema='public' AND table_name='node_deletions' AND column_name='id'")
            .fetch_one(&pool).await.unwrap();
		assert_eq!(identity, ("uuid".to_owned(), "NO".to_owned()));
		let primary_key: Vec<String> = sqlx::query_scalar("SELECT a.attname::text FROM pg_constraint c JOIN pg_attribute a ON a.attrelid=c.conrelid AND a.attnum=ANY(c.conkey) WHERE c.conrelid='public.node_deletions'::regclass AND c.contype='p' ORDER BY a.attnum")
            .fetch_all(&pool).await.unwrap();
		assert_eq!(primary_key, ["id"]);
		let deadline_type: String = sqlx::query_scalar("SELECT data_type FROM information_schema.columns WHERE table_schema='public' AND table_name='node_deletions' AND column_name='purge_after'")
            .fetch_one(&pool).await.unwrap();
		assert_eq!(deadline_type, "timestamp with time zone");
		let trigger: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_trigger WHERE tgrelid='public.node_deletions'::regclass AND tgname='node_deletions_immutable' AND NOT tgisinternal)")
            .fetch_one(&pool).await.unwrap();
		assert!(
			trigger,
			"immutable deletion facts must survive reapplication"
		);
		if pass == 0 {
			executor
				.rollback_migrations(&node_migrations)
				.await
				.unwrap();
			let table: Option<String> =
				sqlx::query_scalar("SELECT to_regclass('public.node_deletions')::text")
					.fetch_one(&pool)
					.await
					.unwrap();
			assert!(table.is_none());
			let function: Option<String> = sqlx::query_scalar(
				"SELECT to_regprocedure('public.aidash_node_deletion_immutable()')::text",
			)
			.fetch_one(&pool)
			.await
			.unwrap();
			assert!(function.is_none());
			let after = recorded_keys(&fixture.connection).await;
			assert_eq!(after.len(), before.len() - node_migrations.len());
			assert!(node_migrations.iter().all(|migration| {
				!after.contains(&(migration.app_label.clone(), migration.name.clone()))
			}));
			executor.apply_migrations(&node_migrations).await.unwrap();
			assert_eq!(recorded_keys(&fixture.connection).await, before);
		}
	}
}

/// The audit target survives physical purge and cannot name another Tenant's
/// Node. HTTP history assertions cannot establish these database constraints.
#[rstest]
#[tokio::test]
async fn node_administration_audit_preserves_permanent_tenant_ownership(
	#[future] fresh_database: MigrationFixture,
) {
	let fixture = fresh_database.await;
	aidash_server::bootstrap::migrations::run(&migration_context(&fixture.url))
		.await
		.unwrap();
	fixture.tenant_root("acme").await;
	fixture.tenant_root("sibling").await;
	let pool = PgPool::connect(&fixture.url).await.unwrap();
	let name = aidash_domain::nodes::NodeName::derived("acme").to_string();
	let insert = "INSERT INTO dashboard_administration_history (id,occurred_at,action,actor_kind,tenant,node) VALUES ($1,clock_timestamp(),'node.purge','deployment_administrator',$2,$3)";
	let wrong_owner = sqlx::query(insert)
		.bind(Uuid::new_v4())
		.bind("sibling")
		.bind(&name)
		.execute(&pool)
		.await
		.unwrap_err();
	assert_eq!(
		wrong_owner.as_database_error().unwrap().code().as_deref(),
		Some("23503")
	);
	let no_owner = sqlx::query(insert)
		.bind(Uuid::new_v4())
		.bind(Option::<String>::None)
		.bind(&name)
		.execute(&pool)
		.await
		.unwrap_err();
	assert_eq!(
		no_owner.as_database_error().unwrap().code().as_deref(),
		Some("23514")
	);
	let id = Uuid::new_v4();
	sqlx::query(insert)
		.bind(id)
		.bind("acme")
		.bind(&name)
		.execute(&pool)
		.await
		.unwrap();
	purge_fixture_node(&pool, "acme", &name).await;
	let retained: (String, String) =
		sqlx::query_as("SELECT tenant,node FROM dashboard_administration_history WHERE id=$1")
			.bind(id)
			.fetch_one(&pool)
			.await
			.unwrap();
	assert_eq!(retained, ("acme".to_owned(), name.clone()));
	let permanent_claim = sqlx::query("DELETE FROM node_names WHERE name=$1")
		.bind(name)
		.execute(&pool)
		.await
		.unwrap_err();
	assert_eq!(
		permanent_claim
			.as_database_error()
			.unwrap()
			.code()
			.as_deref(),
		Some("23503")
	);
	pool.close().await;
}

struct SourceLifetimeMigration {
	app: &'static str,
	physical: &'static str,
	state: &'static str,
}

/// Provenance/session bindings retain their actual owner while a used source
/// can expire. Rollback restores only the named former source-lifetime FK.
#[rstest]
#[case::origin(SourceLifetimeMigration { app: "identity", physical: "0062_task_origin_source_lifetime", state: "0063_task_origin_source_lifetime_state" }, "authorization_task_origins", "authorization_task_origins_source_run_id_fkey", "atomic_write_guard", &["authorization_task_origins_task_id_fkey", "authorization_task_origins_tenant_fkey", "authorization_task_origins_pkey"])]
#[case::execution_task(SourceLifetimeMigration { app: "identity", physical: "0062_task_origin_source_lifetime", state: "0063_task_origin_source_lifetime_state" }, "authorization_execution", "authorization_execution_task_id_fkey", "atomic_write_guard", &["authorization_execution_run_id_fkey", "authorization_execution_credential_id_fkey", "authorization_execution_tenant_fkey", "authorization_execution_pkey", "authorization_execution_subject_chain_check"])]
#[case::execution_workspace(SourceLifetimeMigration { app: "identity", physical: "0062_task_origin_source_lifetime", state: "0063_task_origin_source_lifetime_state" }, "authorization_execution", "authorization_execution_workspace_id_fkey", "atomic_write_guard", &["authorization_execution_run_id_fkey", "authorization_execution_credential_id_fkey", "authorization_execution_tenant_fkey", "authorization_execution_pkey", "authorization_execution_subject_chain_check"])]
#[case::read_workspace(SourceLifetimeMigration { app: "identity", physical: "0062_task_origin_source_lifetime", state: "0063_task_origin_source_lifetime_state" }, "authorization_run_reads", "authorization_run_reads_workspace_id_fkey", "atomic_write_guard", &["authorization_run_reads_run_id_fkey", "authorization_run_reads_tenant_root_fkey", "authorization_run_reads_pkey"])]
#[case::session(SourceLifetimeMigration { app: "execution", physical: "0103_session_area_lifetime", state: "0104_session_area_lifetime_state" }, "core_runs", "core_runs_area_id_fkey", "atomic_write_guard", &["core_runs_run_id_fkey", "core_runs_pkey", "core_runs_tenant_root_fkey"])]
#[tokio::test]
async fn node_purge_source_lifetime_migrations_round_trip_without_weakening_provenance_owners(
	#[future] fresh_database: MigrationFixture,
	#[case] migration: SourceLifetimeMigration,
	#[case] table: &str,
	#[case] source_fk: &str,
	#[case] trigger: &str,
	#[case] required: &[&str],
) {
	use reinhardt::db::migrations::executor::DatabaseMigrationExecutor;
	let SourceLifetimeMigration {
		app,
		physical,
		state,
	} = migration;
	let fixture = fresh_database.await;
	let source =
		FilesystemSource::new(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"));
	let migrations = source.all_migrations().await.unwrap();
	let mut group = migrations
		.iter()
		.filter(|m| m.app_label == app && (m.name == physical || m.name == state))
		.cloned()
		.collect::<Vec<_>>();
	group.sort_by(|a, b| a.name.cmp(&b.name));
	assert_eq!(group.len(), 2);
	assert!(
		group
			.iter()
			.find(|m| m.name == physical)
			.unwrap()
			.database_only
	);
	let logical = build_state_from_files(&source).await.unwrap();
	assert!(
		!logical
			.find_model_by_table(table)
			.unwrap()
			.constraints
			.iter()
			.any(|c| c.name == source_fk),
		"logical source lifetime must match scalar ORM metadata"
	);
	let registered = reinhardt::db::migrations::ProjectState::from_global_registry();
	assert!(
		!registered
			.find_model_by_table(table)
			.unwrap()
			.constraints
			.iter()
			.any(|c| c.name == source_fk)
	);
	// The Thread migrations (#1008) and the `task_executions` rename (#1009)
	// rename tables these reversals name, so the round trip runs on the
	// history just before them.
	// Registry pruning is a separate root. Follow the dependency graph
	// from both roots so later state snapshots stay with their parents.
	let mut plan = MigrationPlan::new();
	plan.migrations = migrations;
	plan.sort().unwrap();
	let before_threads = history_before(
		&plan,
		&[
			("workspaces", "0049_threads"),
			("registry", "0098_prune_definition_fields"),
		],
	);
	let mut executor = DatabaseMigrationExecutor::new(fixture.connection.clone());
	executor.apply_migrations(&before_threads).await.unwrap();
	let pool = fixture.connection.clone().into_postgres().unwrap();
	for (pass, restored) in [false, true, false].into_iter().enumerate() {
		let actual: Vec<String> = sqlx::query_scalar(
			"SELECT conname::text FROM pg_constraint WHERE conrelid=to_regclass($1) ORDER BY conname",
		)
		.bind(format!("public.{table}"))
		.fetch_all(&pool)
		.await
		.unwrap();
		for constraint in required {
			assert!(
				actual.iter().any(|name| name == constraint),
				"{constraint}: {actual:?}"
			);
		}
		assert_eq!(actual.iter().any(|name| name == source_fk), restored);
		let guarded: bool = sqlx::query_scalar(
			"SELECT EXISTS(SELECT 1 FROM pg_trigger WHERE tgrelid=to_regclass($1) AND tgname=$2)",
		)
		.bind(format!("public.{table}"))
		.bind(trigger)
		.fetch_one(&pool)
		.await
		.unwrap();
		assert!(guarded);
		match pass {
			0 => {
				executor.rollback_migrations(&group).await.unwrap();
			}
			1 => {
				executor.apply_migrations(&group).await.unwrap();
			}
			_ => {}
		}
	}
}

/// HTTP proves physical persistence; this owns ORM-state drift and reversible
/// receiver schema changes while preserving the existing Tenant RLS boundary.
#[rstest]
#[tokio::test]
async fn node_purge_receiving_keysets_roundtrip_with_registered_model_state(
	#[future] fresh_database: MigrationFixture,
) {
	use reinhardt::db::migrations::{ProjectState, executor::DatabaseMigrationExecutor};
	let fixture = fresh_database.await;
	let source =
		FilesystemSource::new(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"));
	let migrations = source.all_migrations().await.unwrap();
	let mut executor = DatabaseMigrationExecutor::new(fixture.connection.clone())
		.with_migration_history(migrations.clone());
	executor.apply_migrations(&migrations).await.unwrap();
	let before = recorded_keys(&fixture.connection).await;
	let logical = build_state_from_files(&source).await.unwrap();
	let registered = ProjectState::from_global_registry();
	let tables = ["node_registrations", "node_registration_history"];
	for table in tables {
		for field in ["source_keys", "keys_revision"] {
			let actual = &logical.find_model_by_table(table).unwrap().fields[field];
			let expected = &registered.find_model_by_table(table).unwrap().fields[field];
			assert_eq!(
				reinhardt::db::migrations::ColumnDefinition::from_field_state(field, actual),
				reinhardt::db::migrations::ColumnDefinition::from_field_state(field, expected),
				"{table}.{field}"
			);
		}
	}
	// Rollback reverses its supplied list, so preserve a dependency-sorted
	// transitive closure. Later recovery ownership/cancellation descendants must
	// be reversed before their receiving-keyset prerequisites, too.
	let mut plan = reinhardt::db::migrations::MigrationPlan::new();
	for migration in &migrations {
		plan = plan.with_migration(migration.clone());
	}
	plan.sort().unwrap();
	let mut selected = BTreeSet::from([
		("federation".to_owned(), "0016_receiving_keysets".to_owned()),
		(
			"federation".to_owned(),
			"0017_receiving_keysets_state".to_owned(),
		),
		("identity".to_owned(), "0060_receiving_keysets".to_owned()),
		(
			"identity".to_owned(),
			"0061_receiving_keysets_state".to_owned(),
		),
	]);
	for migration in &plan.migrations {
		if migration
			.dependencies
			.iter()
			.any(|key| selected.contains(key))
		{
			selected.insert((migration.app_label.clone(), migration.name.clone()));
		}
	}
	let receiving = plan
		.migrations
		.into_iter()
		.filter(|migration| {
			selected.contains(&(migration.app_label.clone(), migration.name.clone()))
		})
		.collect::<Vec<_>>();
	let pool = fixture.connection.clone().into_postgres().unwrap();
	for pass in 0..2 {
		for table in tables {
			let columns: Vec<(String,String,String)> = sqlx::query_as("SELECT column_name,data_type,is_nullable FROM information_schema.columns WHERE table_schema='public' AND table_name=$1 AND column_name IN ('source_keys','keys_revision') ORDER BY column_name").bind(table).fetch_all(&pool).await.unwrap();
			assert_eq!(
				columns,
				vec![
					("keys_revision".into(), "bigint".into(), "NO".into()),
					("source_keys".into(), "text".into(), "YES".into())
				],
				"{table}"
			);
			let rls: (bool, bool) = sqlx::query_as(
				"SELECT relrowsecurity,relforcerowsecurity FROM pg_class WHERE oid=to_regclass($1)",
			)
			.bind(format!("public.{table}"))
			.fetch_one(&pool)
			.await
			.unwrap();
			assert_eq!(rls, (true, true), "{table}");
		}
		if pass == 0 {
			executor.rollback_migrations(&receiving).await.unwrap();
			for table in tables {
				let count: i64 = sqlx::query_scalar("SELECT count(*) FROM information_schema.columns WHERE table_schema='public' AND table_name=$1 AND column_name IN ('source_keys','keys_revision')").bind(table).fetch_one(&pool).await.unwrap();
				assert_eq!(count, 0, "{table}");
			}
			executor.apply_migrations(&receiving).await.unwrap();
			assert_eq!(recorded_keys(&fixture.connection).await, before);
		}
	}
}

/// Scalar Node evidence belongs to permanent identity without making the
/// catalog permanent or changing the ORM's physical-only FK contract.
#[rstest]
#[case::registration(
	"federation",
	"0020_node_registration_recovery_ownership",
	None,
	"node_registrations",
	"node_registrations_node_fkey",
	"node_registrations_tenant_root_fkey"
)]
#[case::event(
	"execution",
	"0103_session_area_lifetime",
	Some("0104_session_area_lifetime_state"),
	"events",
	"events_node_fkey",
	"events_tenant_root_fkey"
)]
#[tokio::test]
async fn node_purge_registration_recovery_ownership_roundtrips_without_a_catalog_shell(
	#[future] fresh_database: MigrationFixture,
	#[case] app: &str,
	#[case] physical: &str,
	#[case] state: Option<&str>,
	#[case] table: &str,
	#[case] node_fk: &str,
	#[case] tenant_fk: &str,
) {
	use reinhardt::db::migrations::{ProjectState, executor::DatabaseMigrationExecutor};
	let fixture = fresh_database.await;
	let source =
		FilesystemSource::new(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"));
	let migrations = source.all_migrations().await.unwrap();
	let mut group = migrations
		.iter()
		.filter(|migration| {
			migration.app_label == app
				&& (migration.name == physical || state == Some(migration.name.as_str()))
		})
		.cloned()
		.collect::<Vec<_>>();
	group.sort_by(|a, b| a.name.cmp(&b.name));
	assert_eq!(group.len(), 1 + usize::from(state.is_some()));
	assert!(
		group
			.iter()
			.find(|m| m.name == physical)
			.unwrap()
			.database_only
	);
	for state in [
		build_state_from_files(&source).await.unwrap(),
		ProjectState::from_global_registry(),
	] {
		assert!(
			!state
				.find_model_by_table(table)
				.unwrap()
				.constraints
				.iter()
				.any(|constraint| constraint.name == node_fk)
		);
	}
	let mut executor = DatabaseMigrationExecutor::new(fixture.connection.clone())
		.with_migration_history(migrations.clone());
	executor.apply_migrations(&migrations).await.unwrap();
	if table == "events" {
		// The historical event migration also restores the Run-to-Area key.
		// Restore the tables and columns that key names for this round trip.
		let mut later = Vec::new();
		for name in ["0200_detach_run_area_bindings", "0201_retire_area_holds"] {
			later.push(source.get_migration("execution", name).await.unwrap());
		}
		executor.rollback_migrations(&later).await.unwrap();
	}
	let pool = fixture.connection.clone().into_postgres().unwrap();
	for (pass, parent) in ["node_names", "nodes", "node_names"]
		.into_iter()
		.enumerate()
	{
		let actual: (String, String) = sqlx::query_as("SELECT confrelid::regclass::text, pg_get_constraintdef(oid) FROM pg_constraint WHERE conrelid=to_regclass($1) AND conname=$2").bind(table).bind(node_fk).fetch_one(&pool).await.unwrap();
		assert_eq!(actual.0, parent);
		assert!(
			actual.1.contains(if parent == "node_names" {
				"FOREIGN KEY (node, tenant) REFERENCES node_names(name, tenant)"
			} else {
				"FOREIGN KEY (tenant, node) REFERENCES nodes(tenant, name)"
			}),
			"{actual:?}"
		);
		let root: bool = sqlx::query_scalar(
			"SELECT EXISTS(SELECT 1 FROM pg_constraint WHERE conrelid=to_regclass($1) AND conname=$2)",
		)
		.bind(table)
		.bind(tenant_fk)
		.fetch_one(&pool)
		.await
		.unwrap();
		assert!(root);
		let rls: (bool, bool) = sqlx::query_as(
			"SELECT relrowsecurity,relforcerowsecurity FROM pg_class WHERE oid=to_regclass($1)",
		)
		.bind(table)
		.fetch_one(&pool)
		.await
		.unwrap();
		assert_eq!(rls, (true, true));
		match pass {
			0 => {
				executor.rollback_migrations(&group).await.unwrap();
			}
			1 => {
				executor.apply_migrations(&group).await.unwrap();
			}
			_ => {}
		}
	}
	if table == "events" {
		fixture.tenant_root("event-owner").await;
		fixture.tenant_root("event-other").await;
		let node = aidash_domain::nodes::NodeName::derived("event-owner").to_string();
		let id = Uuid::new_v4();
		let insert = "INSERT INTO events(id,tenant,node,kind,data) VALUES ($1,$2,$3,'fixture.retained','{}')";
		let foreign = sqlx::query(insert)
			.bind(Uuid::new_v4())
			.bind("event-other")
			.bind(&node)
			.execute(&pool)
			.await
			.unwrap_err();
		assert_eq!(
			foreign.as_database_error().unwrap().code().as_deref(),
			Some("23503")
		);
		sqlx::query(insert)
			.bind(id)
			.bind("event-owner")
			.bind(&node)
			.execute(&pool)
			.await
			.unwrap();
		sqlx::query(insert)
			.bind(Uuid::new_v4())
			.bind("event-owner")
			.bind(Option::<String>::None)
			.execute(&pool)
			.await
			.unwrap();
		purge_fixture_node(&pool, "event-owner", &node).await;
		let retained: (String, String) =
			sqlx::query_as("SELECT tenant,node FROM events WHERE id=$1")
				.bind(id)
				.fetch_one(&pool)
				.await
				.unwrap();
		assert_eq!(retained, ("event-owner".to_owned(), node.clone()));
		let permanent = sqlx::query("DELETE FROM node_names WHERE name=$1")
			.bind(node)
			.execute(&pool)
			.await
			.unwrap_err();
		assert_eq!(
			permanent.as_database_error().unwrap().code().as_deref(),
			Some("23503")
		);
	}
}

#[rstest]
#[tokio::test]
async fn memory_role_migration_accepts_agent_model_and_optional_embedding(
	#[future] fresh_database: MigrationFixture,
) {
	let fixture = fresh_database.await;
	fixture
		.migrate_before_goals(REGISTRY_PRUNING_MIGRATIONS)
		.await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let mut policy: serde_json::Value = serde_json::from_str(include_str!(
		"../../../../../tests/fixtures/native_memory_policy_baseline.json"
	))
	.unwrap();
	// The history stops before registry/0105, whose validator drops the memory
	// token and cost bounds; the earlier validator still requires them.
	policy["bounds"]["max_model_tokens"] = json!(8192);
	policy["bounds"]["max_cost_micros"] = json!(1000);
	policy["reranker"] = json!({"id":"fixture-reranker","version":"1.0.0"});
	policy["tokenizer"] = json!({"id":"fixture-tokenizer","version":"1.0.0"});
	for role in ["extraction", "derivation", "reflection"] {
		policy[role] = json!("agent_model");
	}
	policy["embedding"] = serde_json::Value::Null;
	let config = json!({"engine":"hindsight_rust", "policy":policy});
	assert!(
		contract_accepts(
			&pool,
			"aidash_native_context_is_valid",
			vec![config.clone(), json!("memory")]
		)
		.await
	);
	fixture.tenant_root("acme").await;
	let mut tx = aidash_server::database::scope::begin_fixture_deployment(&pool)
		.await
		.unwrap();
	for (id, kind, definition) in [
		("fixture-reranker", "reranker", json!({"provider":"rrf"})),
		(
			"fixture-tokenizer",
			"tokenizer",
			json!({"provider":"utf8_upper_bound"}),
		),
		("fixture-memory", "memory", config.clone()),
	] {
		let entry = json!({"id":id,"version":"1.0.0","kind":kind,"name":{"en":"Fixture"},"description":{"en":"Fixture"},"config":definition});
		let insert = Query::insert()
			.into_table(Alias::new("registry"))
			.columns(["tenant", "id", "version", "kind", "metadata"].map(Alias::new))
			.from_subquery(
				Query::select()
					.expr(Expr::value("acme"))
					.expr(Expr::value(id))
					.expr(Expr::value("1.0.0"))
					.expr(Expr::value(kind))
					.expr(Expr::value(entry))
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder);
		sqlx::query(&insert).execute(&mut *tx).await.unwrap();
	}
	let select = Query::select()
		.column(Alias::new("role"))
		.from(Alias::new("registry_memory_role_refs"))
		.and_where(Expr::col("tenant").eq("acme"))
		.and_where(Expr::col("source_id").eq("fixture-memory"))
		.order_by(Alias::new("role"), reinhardt::query::Order::Asc)
		.to_string(PostgresQueryBuilder);
	let roles: Vec<String> = sqlx::query_scalar(&select)
		.fetch_all(&mut *tx)
		.await
		.unwrap();
	assert_eq!(roles, ["reranker", "tokenizer"]);
	tx.rollback().await.unwrap();
	let mut invalid = config;
	invalid["policy"]["extraction"] = json!("unknown");
	assert!(
		!contract_accepts(
			&pool,
			"aidash_native_context_is_valid",
			vec![invalid, json!("memory")]
		)
		.await
	);
}

#[rstest]
#[tokio::test]
async fn context_sources_migration_accepts_exact_native_policies_and_rejects_mismatched_operations(
	#[future] fresh_database: MigrationFixture,
) {
	let fixture = fresh_database.await;
	fixture.migrate().await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let accepts = |config: serde_json::Value| {
		let pool = pool.clone();
		async move {
			contract_accepts(
				&pool,
				"aidash_context_is_valid",
				vec![config, json!("source")],
			)
			.await
		}
	};
	let declaration = json!({"provider":"aidash.native-context/1","operation":"workspace_retrieval","tools":{"read":[],"write":[],"detail":null},"pin":{"policy":"always"},"query":"accepted-inputs-first@1"});
	let configured = json!({"schema_version":1,"source":{"adapter":"workspace_retrieval"},"context_source":declaration});
	assert!(
		accepts(json!({"schema_version":1,"source":{"adapter":"workspace_observation"}})).await
	);
	assert!(accepts(configured.clone()).await);
	let tool = json!({"registry_deployment":"aidash://test","id":"shared-tool","version":"1.0.0"});
	let mut shared_roles = configured.clone();
	shared_roles["context_source"]["tools"]["read"] = json!([tool]);
	shared_roles["context_source"]["tools"]["write"] = json!([tool]);
	assert!(
		accepts(shared_roles.clone()).await,
		"one exact Tool may serve both roles"
	);
	for role in ["read", "write"] {
		let mut duplicate = shared_roles.clone();
		duplicate["context_source"]["tools"][role] = json!([tool, tool]);
		assert!(
			!accepts(duplicate).await,
			"duplicates within {role} must be rejected"
		);
	}
	for (field, value) in [
		("provider", json!("unavailable.provider")),
		("operation", json!("skills")),
		("query", json!("unknown@1")),
		("query", json!("task-inputs@1")),
		("required_home", json!("true")),
	] {
		let mut invalid = configured.clone();
		invalid["context_source"][field] = value;
		assert!(!accepts(invalid.clone()).await, "{invalid}");
	}
	let mut unnamed = configured.clone();
	unnamed["context_source"]
		.as_object_mut()
		.unwrap()
		.remove("query");
	assert!(
		!accepts(unnamed).await,
		"a stored declaration names its policy"
	);
	let mut unknown = configured;
	unknown["context_source"]["unknown"] = json!(true);
	assert!(!accepts(unknown).await);
}

/// The retired Query Policy leaves the contract only once nothing stored still
/// uses it, by name or by the omission that meant it. Built-in Memory is exempt,
/// since every earlier local Run pins it.
#[rstest]
#[tokio::test]
async fn the_retired_query_policy_refuses_the_upgrade_while_still_stored(
	#[future] fresh_database: MigrationFixture,
) {
	use aidash_server::apps::registry::{models::Definition, services::states::DefinitionKind};
	// Arrange: the contract as it was before the retirement.
	let fixture = fresh_database.await;
	fixture.migrate().await;
	fixture.tenant_root("acme").await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let migration =
		FilesystemSource::new(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"))
			.all_migrations()
			.await
			.unwrap()
			.into_iter()
			.find(|m| m.app_label == "registry" && m.name == "0132_accepted_inputs_query_policy")
			.unwrap();
	let mut executor =
		reinhardt::db::migrations::DatabaseMigrationExecutor::new(fixture.connection.clone());
	executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap();
	let config = json!({"schema_version":1,"source":{"adapter":"workspace_retrieval"},
		"context_source":{"provider":"aidash.native-context/1","operation":"workspace_retrieval",
			"tools":{"read":[],"write":[],"detail":null},"query":"task-inputs@1"}});
	let with_query = |query: Option<&str>| {
		let mut config = config.clone();
		let declaration = config["context_source"].as_object_mut().unwrap();
		match query {
			Some(query) => declaration.insert("query".into(), json!(query)),
			None => declaration.remove("query"),
		};
		config
	};
	let accepts = || {
		contract_accepts(
			&pool,
			"aidash_context_is_valid",
			vec![config.clone(), json!("source")],
		)
	};
	assert!(accepts().await, "rollback restores the earlier contract");
	let pinned = |id: &str, declaration: serde_json::Value| {
		json!({"binding_snapshot":{"definitions":[{"definition":{"id":id,"kind":"memory","config":{
			"context_source":declaration}}}]}})
	};

	// Act / Assert: a stored definition refuses the upgrade.
	let undeclared = json!({"schema_version":1,"source":{"adapter":"workspace_retrieval"}});
	let lease = DatabaseConnectionLease::register(fixture.connection.clone()).unwrap();
	let mut connection = lease.handle();
	for (id, config) in [
		("named", config.clone()),
		("omitted", with_query(None)),
		("current", with_query(Some("accepted-inputs-first@1"))),
		("undeclared", undeclared),
	] {
		let stored = Definition::build()
			.tenant("acme")
			.id(id)
			.version("1.0.0")
			.kind(DefinitionKind::Source)
			.metadata(
				json!({"id":id,"version":"1.0.0","kind":"source","name":{"en":"Recent"},
					"description":{"en":"Migration test"},"config":config})
				.into(),
			)
			.finish();
		Definition::objects()
			.create_with_conn(&mut connection, &stored)
			.await
			.unwrap();
	}
	let mut refused = async |reason: &str| {
		let error = executor
			.apply_migrations(std::slice::from_ref(&migration))
			.await
			.unwrap_err()
			.to_string();
		assert!(error.contains(reason), "{error}");
	};
	// The fixture writes directly, outside the workflows that own these tables.
	sqlx::query("ALTER TABLE registry DISABLE TRIGGER USER")
		.execute(&pool)
		.await
		.unwrap();
	// Each of the two alone is enough.
	for id in ["named", "omitted"] {
		refused("definitions use task-inputs@1").await;
		assert!(accepts().await, "a refused upgrade keeps the contract");
		sqlx::query("DELETE FROM registry WHERE id = $1")
			.bind(id)
			.execute(&pool)
			.await
			.unwrap();
	}
	sqlx::query("ALTER TABLE registry ENABLE TRIGGER USER")
		.execute(&pool)
		.await
		.unwrap();

	// A published package that names the policy is immutable history. It stays
	// and never blocks the upgrade, with its own triggers in force.
	sqlx::query("ALTER TABLE marketplace_versions DISABLE TRIGGER USER")
		.execute(&pool)
		.await
		.unwrap();
	let manifest = json!({"entity":{"kind":"source","config":config}}).to_string();
	sqlx::query("INSERT INTO marketplace_versions (key, document, repository, owner, package_id, version, kind, source_id, source_version, source_content) VALUES ('fixture', $1, 'r', 'o', 'p', '1', 'source', 'a', '1', '')")
		.bind(json!({"manifest_source":manifest})).execute(&pool).await.unwrap();
	sqlx::query("ALTER TABLE marketplace_versions ENABLE TRIGGER USER")
		.execute(&pool)
		.await
		.unwrap();
	sqlx::query("DELETE FROM marketplace_versions WHERE key = 'fixture'")
		.execute(&pool)
		.await
		.expect_err("a published package cannot be deleted");

	// A Run that pins such a definition does refuse it. A stand-in holds the snapshots, apart from the
	// Task executions' lifecycle constraints.
	sqlx::query("ALTER TABLE public.task_executions RENAME TO saved_task_executions")
		.execute(&pool)
		.await
		.unwrap();
	sqlx::query("CREATE TABLE public.task_executions (context jsonb NOT NULL)")
		.execute(&pool)
		.await
		.unwrap();
	for (id, declaration) in [
		("aidash.memory", json!({"query":"task-inputs@1"})),
		("tenant.current", json!({"query":"accepted-inputs-first@1"})),
		("tenant.undeclared", serde_json::Value::Null),
		("tenant.named", json!({"query":"task-inputs@1"})),
		("tenant.omitted", json!({})),
	] {
		sqlx::query("INSERT INTO public.task_executions (context) VALUES ($1)")
			.bind(pinned(id, declaration))
			.execute(&pool)
			.await
			.unwrap();
	}
	for id in ["tenant.named", "tenant.omitted"] {
		refused("Runs pin definitions that use task-inputs@1").await;
		sqlx::query("DELETE FROM public.task_executions WHERE strpos(context::text, $1) > 0")
			.bind(id)
			.execute(&pool)
			.await
			.unwrap();
	}

	// What is left names the current policy, declares none, or is the built-in
	// Memory of an earlier Run, so the upgrade applies and keeps every row.
	executor
		.apply_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap();
	assert!(!accepts().await);
	let kept: Vec<String> = sqlx::query_scalar(
		"SELECT id FROM registry WHERE id IN ('named','omitted','current','undeclared') ORDER BY id",
	)
	.fetch_all(&pool)
	.await
	.unwrap();
	assert_eq!(kept, ["current", "undeclared"]);
	let packages: i64 =
		sqlx::query_scalar("SELECT count(*) FROM marketplace_versions WHERE key = 'fixture'")
			.fetch_one(&pool)
			.await
			.unwrap();
	assert_eq!(packages, 1);
}

#[rstest]
#[tokio::test]
async fn existing_conversations_receive_distinct_dedicated_scratch_spaces(
	#[future] fresh_database: MigrationFixture,
) {
	let fixture = fresh_database.await;
	fixture
		.migrate_before_goals(&[
			("workspaces", "0021_conversation_scratch_space"),
			("workspaces", "0022_scratch_space_model_state"),
			("workspaces", "0023_scratch_node_index"),
			("workspaces", "0024_workspace_scratch_space"),
			("workspaces", "0025_scratch_workspace_model_state"),
			("workspaces", "0026_scratch_binding_indexes"),
			("workspaces", "0027_task_journal_range"),
			("workspaces", "0028_attachment_description"),
			("workspaces", "0029_schedules"),
			("workspaces", "0030_schedules_row_level_security"),
			("workspaces", "0031_schedules_model_state"),
			("workspaces", "0032_duties"),
			("workspaces", "0033_duty_checks"),
			("workspaces", "0034_duties_state"),
			("workspaces", "0035_duty_triggers"),
			("workspaces", "0036_duty_triggers_row_level_security"),
			("workspaces", "0037_duty_triggers_state"),
			("workspaces", "0038_task_duty"),
			("workspaces", "0039_duty_scripts"),
			("workspaces", "0040_duty_scripts_row_level_security"),
			("workspaces", "0041_duty_scripts_state"),
			("workspaces", "0043_duty_trigger_from_node"),
			("workspaces", "0044_duty_trigger_node_event_check"),
			("workspaces", "0047_duty_creating_task"),
			("workspaces", "0049_threads"),
			("workspaces", "0050_threads_state"),
			("execution", "0148_threads"),
			("execution", "0149_threads_state"),
			("execution", "0150_task_executions"),
			("execution", "0151_task_executions_state"),
			("execution", "0152_stint_leases"),
			("execution", "0153_area_queue_sleep"),
			("execution", "0154_worker_stints"),
			("execution", "0155_model_calls"),
			("execution", "0156_model_call_state"),
			("execution", "0157_stdio_session_recheck"),
			("execution", "0160_stdio_session_model_state"),
			("execution", "0161_generation_subnode_cleanup"),
			("execution", "0162_scope_host_debits"),
			("execution", "0163_scope_host_debit_state"),
			("execution", "0164_model_call_recovery"),
			("execution", "0165_background_time_limit"),
			("execution", "0166_scope_connection_debits"),
			("execution", "0167_activation_stream_position"),
			("execution", "0168_activation_stream_model_state"),
			("execution", "0169_auxiliary_dispatch_deployment"),
			("execution", "0170_setting_requests"),
			("execution", "0171_setting_requests_state"),
			("execution", "0172_artifact_file_retention"),
			("execution", "0185_handover_previews"),
			("execution", "0186_handover_previews_state"),
			("execution", "0187_plugin_data_file_count"),
			("execution", "0197_unorder_runs"),
			("execution", "0198_unordered_run_bindings"),
			("execution", "0199_unpin_live_previews"),
			("execution", "0200_detach_run_area_bindings"),
			("execution", "0201_retire_area_holds"),
			("execution", "0202_tus_uploads"),
			("execution", "0203_tus_upload_model_state"),
			("execution", "0204_drive_copy_contract"),
			("execution", "0205_capacity_limits"),
			("execution", "0206_capacity_limits_state"),
			("execution", "0207_dependency_outages"),
			("execution", "0208_dependency_outages_state"),
			("execution", "0220_drive_read_dependencies"),
			("execution", "0221_drive_read_dependencies_state"),
			("execution", "0225_task_execution_pods"),
			("execution", "0226_task_execution_pod_state"),
			("execution", "0235_task_layer_fold"),
			("execution", "0236_task_layer_fold_state"),
			("execution", "0237_completion_fold_leftovers"),
			("execution", "0238_completion_fold_leftovers_state"),
			("execution", "0209_reopen_judge"),
			("execution", "0210_conducted_members"),
			("execution", "0211_question_recipient"),
			("execution", "0212_conducted_members_state"),
			("execution", "0213_addressed_question_run_scope"),
			("execution", "0239_merge_topology_and_task_layers"),
			("execution", "0239_completion_attachment_limits"),
			("execution", "0240_generation_actual_usage"),
			("execution", "0241_generation_actual_usage_state"),
			("execution", "0242_external_agent_history"),
			("execution", "0243_external_agent_history_state"),
			("execution", "0244_external_agent_sign_in"),
			("execution", "0245_external_agent_sign_in_state"),
			("execution", "0246_model_relations"),
			("execution", "0246_merge_topology_and_actual_usage"),
			("execution", "0247_task_layer_sources"),
			("execution", "0248_task_layer_release"),
			("execution", "0249_task_capacity_waits"),
			("execution", "0250_invocation_unrecorded"),
			("execution", "0251_invocation_unrecorded_state"),
			("execution", "0252_task_layer_unsaved"),
			("execution", "0253_inference_attempt_throttle"),
			("execution", "0254_task_pod_reservation"),
			("execution", "0255_task_capacity_wait_kind"),
			("execution", "0256_subnode_journal"),
			("execution", "0274_execution_cell_keys"),
			("execution", "0275_merge_subnode_journal_and_cells"),
			("execution", "0284_workload_egress_credentials"),
			("execution", "0285_gateway_row_locks"),
			("execution", "0286_merge_collaboration_execution_heads"),
			("execution", "0287_subnode_journal_index_state"),
			("execution", "0288_subnode_journal_primary_key_state"),
			("execution", "0289_journal_and_egress_constraint_state"),
			("execution", "0290_remote_preview_read_locks"),
			("execution", "0291_journal_tenant_roots"),
			("execution", "0292_egress_service_version"),
			("execution", "0293_egress_attachment_deadline"),
			("execution", "0294_task_layer_captures"),
			("execution", "0295_task_layer_captures_state"),
			("execution", "0296_tenant_references"),
			("execution", "0297_task_layer_storage"),
			("execution", "0298_merge_topology_and_model_relations"),
			("execution", "0299_task_layer_preservation_blocked"),
			("execution", "0247_external_agent_exchange_tenant"),
			("execution", "0300_merge_topology_and_external_agent_tenant"),
			("execution", "0301_layer_capture_relation"),
			("execution", "0302_egress_credential_relations"),
			("execution", "0303_provider_usage"),
			("execution", "0304_provider_usage_state"),
			("execution", "0303_context_journals"),
			("execution", "0303_task_pod_base_update"),
			("execution", "0304_context_journals_state"),
			("execution", "0301_task_layer_state_machines"),
			("execution", "0302_task_layer_state_machines_state"),
			("execution", "0303_task_layer_copy_and_fold"),
			("execution", "0304_task_layer_copy_and_fold_state"),
			("execution", "0305_event_publication"),
			("execution", "0306_upload_transfer_leases"),
			("execution", "0307_placement_wait_indexes"),
			("execution", "0308_placement_wait_fence"),
			("execution", "0303_cache_diagnostics"),
			("execution", "0304_cache_retention"),
			("execution", "0309_merge_placement_and_cache"),
			("execution", "0310_ask_delivery"),
			("execution", "0310_merge_placement_and_journals"),
			("execution", "0310_merge_task_pod_base_update"),
			("execution", "0310_run_causes"),
			("execution", "0311_run_leases"),
			("execution", "0312_run_inbox_heads"),
			("execution", "0313_card_heads"),
			("execution", "0314_settle_requests"),
			("execution", "0315_trigger_locks"),
			("execution", "0316_card_effects"),
			("execution", "0317_run_interventions"),
			("execution", "0318_merge_runner_and_card_writer"),
			("execution", "0319_merge_interventions_and_runner"),
			("execution", "0320_merge_ask_delivery"),
			("execution", "0321_merge_context_journals"),
			("execution", "0322_merge_provider_usage"),
			("execution", "0323_task_settlements"),
			("execution", "0324_external_agent_profile_holds"),
			("execution", "0325_external_agent_profile_holds_state"),
			("execution", "0326_settle_wait_state"),
			("execution", "0327_conductor_request_ledgers"),
			("execution", "0328_blob_deletion_fencing"),
			("execution", "0329_checkpoint_trees"),
			("execution", "0330_checkpoint_trees_state"),
			("execution", "0331_activation_wake_schedule"),
			("execution", "0332_card_judge_requests"),
			("execution", "0333_drive_job_staging"),
			("execution", "0334_drive_job_staging_state"),
			("execution", "0335_journal_maintenance"),
			("execution", "0336_cancelled_failure_delivery_backoff"),
			("execution", "0337_pod_heartbeats"),
			("execution", "0338_staging_claims"),
			("execution", "0339_pinned_definition_locks"),
			("identity", "0110_threads"),
			("identity", "0111_thread_member_policy"),
			("identity", "0112_budget_lineage"),
			("identity", "0113_budget_notice_delivery"),
			("identity", "0114_policy_revision_backfill"),
			("identity", "0115_suspension_resume_refusal"),
			("identity", "0118_mcp_client_sign_in"),
			("identity", "0119_model_approval_scope"),
			("identity", "0120_oauth_client_provider"),
			("identity", "0124_site_signins"),
			("identity", "0125_site_signins_rls"),
			("identity", "0126_site_signins_state"),
			("knowledge", "0058_threads"),
			("knowledge", "0059_threads_state"),
			("knowledge", "0060_engine_job_error_detail"),
			("knowledge", "0061_keyless_openai_compatible"),
			("knowledge", "0062_thread_index_fallback"),
			("knowledge", "0063_deletion_marks"),
			("knowledge", "0064_memory_read_source_lifetime"),
			("federation", "0030_threads"),
			("federation", "0031_transaction_parts"),
			("federation", "0032_transaction_parts_state"),
			("workspaces", "0060_duty_template"),
			("workspaces", "0061_duty_template_check"),
			("workspaces", "0062_task_duty_script"),
			("workspaces", "0063_duty_deliveries"),
			("workspaces", "0064_duty_deliveries_row_level_security"),
			("workspaces", "0065_duty_pending_events"),
			("workspaces", "0066_deleted_duty_flow_ancestry"),
			("workspaces", "0067_task_duty_start"),
			("workspaces", "0068_task_models"),
			("workspaces", "0071_node_scratch_spaces"),
			("workspaces", "0072_default_scratch_index"),
			("workspaces", "0073_thread_scratch_wipes"),
			("workspaces", "0074_conducted_threads"),
			("workspaces", "0075_thread_card_number_index"),
			("workspaces", "0076_thread_topology"),
			("workspaces", "0077_nested_threads"),
			("workspaces", "0078_saved_topology"),
			("workspaces", "0079_duty_topology"),
			("workspaces", "0080_duty_team_choice"),
			("workspaces", "0081_node_handoffs"),
			("workspaces", "0082_nested_threads_state"),
			("workspaces", "0083_thread_root_failed_at"),
			("workspaces", "0084_duty_scratch_space"),
			("workspaces", "0085_conducted_task_plan"),
			("workspaces", "0086_duty_plan_waits"),
			("workspaces", "0087_task_plan_revisions"),
			("workspaces", "0088_node_handoff_cards"),
			("workspaces", "0089_task_plan_node_stops"),
			("workspaces", "0090_nested_task_plan_threads"),
			("workspaces", "0091_thread_queue_limits"),
			("workspaces", "0092_thread_queue_limits_row_level_security"),
			("workspaces", "0093_duty_scratch_space_halt"),
			("workspaces", "0094_task_work_queue_item"),
			("workspaces", "0095_drop_unreadable_topologies"),
			("workspaces", "0096_external_agent_findings_requirements"),
			("workspaces", "0097_playbooks"),
			("workspaces", "0098_duty_playbook_halt"),
			("workspaces", "0136_webhook_secret_version"),
			("workspaces", "0137_merge_webhook_secrets_and_findings"),
			("workspaces", "0138_webhook_secret_deletions"),
			("workspaces", "0139_durable_event_intake"),
			("workspaces", "0140_durable_event_intake_checks"),
			("workspaces", "0141_tenant_references"),
			("workspaces", "0074_task_outcome"),
			("workspaces", "0075_model_relations"),
			("workspaces", "0076_task_directive_requirements"),
			("workspaces", "0142_merge_topology_and_model_relations"),
			(
				"workspaces",
				"0143_merge_topology_and_task_directive_requirements",
			),
			("workspaces", "0144_thread_card_relation"),
			("workspaces", "0145_drop_task_plan_node_stops"),
			("workspaces", "0146_scratch_space_heartbeats"),
			("workspaces", "0147_collections"),
			("workspaces", "0148_collections_row_level_security"),
			("workspaces", "0149_collections_state"),
			("workspaces", "0150_app_aidash_data"),
			("workspaces", "0151_app_aidash_data_row_level_security"),
			("workspaces", "0152_app_aidash_data_state"),
			("workspaces", "0153_merge_heartbeats_and_app_data"),
			("workspaces", "0154_task_abandoned_by_run"),
			("workspaces", "0155_deliverable_lineage_taint"),
			("workspaces", "0156_queue_limit_tombstones"),
			("workspaces", "0157_task_updated_at"),
		])
		.await;
	fixture.tenant_root("scratch-upgrade").await;
	let node = aidash_domain::nodes::NodeName::derived("scratch-upgrade").to_string();
	let workspace_id = Uuid::new_v4();
	let sql = Query::insert()
		.into_table(Alias::new("workspaces"))
		.columns(["id", "tenant", "node", "title", "goal", "state", "revision"].map(Alias::new))
		.values_panic::<_, reinhardt::query::Value>([
			workspace_id.into(),
			"scratch-upgrade".into(),
			node.clone().into(),
			"Legacy conversation".into(),
			"Upgrade".into(),
			json!({}).into(),
			0_i64.into(),
		])
		.to_string(PostgresQueryBuilder);
	fixture.connection.execute(&sql, vec![]).await.unwrap();
	let ids = [Uuid::new_v4(), Uuid::new_v4()];
	for id in ids {
		let sql = Query::insert()
			.into_table(Alias::new("conversations"))
			.columns(
				[
					"id",
					"tenant",
					"workspace_id",
					"target",
					"target_kind",
					"created_by",
					"created_at",
				]
				.map(Alias::new),
			)
			.values_panic::<_, reinhardt::query::Value>([
				id.into(),
				"scratch-upgrade".into(),
				workspace_id.into(),
				"assistant".into(),
				"agent".into(),
				"alice".into(),
				chrono::DateTime::parse_from_rfc3339("2020-01-01T00:00:00Z")
					.unwrap()
					.with_timezone(&chrono::Utc)
					.into(),
			])
			.to_string(PostgresQueryBuilder);
		fixture.connection.execute(&sql, vec![]).await.unwrap();
	}
	let before_backfill = chrono::Utc::now();
	fixture
		.migrate_before_goals(&[
			("workspaces", "0024_workspace_scratch_space"),
			("workspaces", "0025_scratch_workspace_model_state"),
			("workspaces", "0026_scratch_binding_indexes"),
			("workspaces", "0027_task_journal_range"),
			("workspaces", "0028_attachment_description"),
			("workspaces", "0029_schedules"),
			("workspaces", "0030_schedules_row_level_security"),
			("workspaces", "0031_schedules_model_state"),
			("workspaces", "0032_duties"),
			("workspaces", "0033_duty_checks"),
			("workspaces", "0034_duties_state"),
			("workspaces", "0035_duty_triggers"),
			("workspaces", "0036_duty_triggers_row_level_security"),
			("workspaces", "0037_duty_triggers_state"),
			("workspaces", "0038_task_duty"),
			("workspaces", "0039_duty_scripts"),
			("workspaces", "0040_duty_scripts_row_level_security"),
			("workspaces", "0041_duty_scripts_state"),
			("workspaces", "0043_duty_trigger_from_node"),
			("workspaces", "0044_duty_trigger_node_event_check"),
			("workspaces", "0047_duty_creating_task"),
			("workspaces", "0049_threads"),
			("workspaces", "0050_threads_state"),
			("execution", "0148_threads"),
			("execution", "0149_threads_state"),
			("execution", "0150_task_executions"),
			("execution", "0151_task_executions_state"),
			("execution", "0152_stint_leases"),
			("execution", "0153_area_queue_sleep"),
			("execution", "0154_worker_stints"),
			("execution", "0155_model_calls"),
			("execution", "0156_model_call_state"),
			("execution", "0157_stdio_session_recheck"),
			("execution", "0160_stdio_session_model_state"),
			("execution", "0161_generation_subnode_cleanup"),
			("execution", "0162_scope_host_debits"),
			("execution", "0163_scope_host_debit_state"),
			("execution", "0164_model_call_recovery"),
			("execution", "0165_background_time_limit"),
			("execution", "0166_scope_connection_debits"),
			("execution", "0167_activation_stream_position"),
			("execution", "0168_activation_stream_model_state"),
			("execution", "0169_auxiliary_dispatch_deployment"),
			("execution", "0170_setting_requests"),
			("execution", "0171_setting_requests_state"),
			("execution", "0172_artifact_file_retention"),
			("execution", "0185_handover_previews"),
			("execution", "0186_handover_previews_state"),
			("execution", "0187_plugin_data_file_count"),
			("execution", "0197_unorder_runs"),
			("execution", "0198_unordered_run_bindings"),
			("execution", "0199_unpin_live_previews"),
			("execution", "0200_detach_run_area_bindings"),
			("execution", "0201_retire_area_holds"),
			("execution", "0202_tus_uploads"),
			("execution", "0203_tus_upload_model_state"),
			("execution", "0204_drive_copy_contract"),
			("execution", "0205_capacity_limits"),
			("execution", "0206_capacity_limits_state"),
			("execution", "0207_dependency_outages"),
			("execution", "0208_dependency_outages_state"),
			("execution", "0220_drive_read_dependencies"),
			("execution", "0221_drive_read_dependencies_state"),
			("execution", "0225_task_execution_pods"),
			("execution", "0226_task_execution_pod_state"),
			("execution", "0235_task_layer_fold"),
			("execution", "0236_task_layer_fold_state"),
			("execution", "0237_completion_fold_leftovers"),
			("execution", "0238_completion_fold_leftovers_state"),
			("execution", "0209_reopen_judge"),
			("execution", "0210_conducted_members"),
			("execution", "0211_question_recipient"),
			("execution", "0212_conducted_members_state"),
			("execution", "0213_addressed_question_run_scope"),
			("execution", "0239_merge_topology_and_task_layers"),
			("execution", "0239_completion_attachment_limits"),
			("execution", "0240_generation_actual_usage"),
			("execution", "0241_generation_actual_usage_state"),
			("execution", "0242_external_agent_history"),
			("execution", "0243_external_agent_history_state"),
			("execution", "0244_external_agent_sign_in"),
			("execution", "0245_external_agent_sign_in_state"),
			("execution", "0246_model_relations"),
			("execution", "0246_merge_topology_and_actual_usage"),
			("execution", "0247_task_layer_sources"),
			("execution", "0248_task_layer_release"),
			("execution", "0249_task_capacity_waits"),
			("execution", "0250_invocation_unrecorded"),
			("execution", "0251_invocation_unrecorded_state"),
			("execution", "0252_task_layer_unsaved"),
			("execution", "0253_inference_attempt_throttle"),
			("execution", "0254_task_pod_reservation"),
			("execution", "0255_task_capacity_wait_kind"),
			("execution", "0256_subnode_journal"),
			("execution", "0274_execution_cell_keys"),
			("execution", "0275_merge_subnode_journal_and_cells"),
			("execution", "0284_workload_egress_credentials"),
			("execution", "0285_gateway_row_locks"),
			("execution", "0286_merge_collaboration_execution_heads"),
			("execution", "0287_subnode_journal_index_state"),
			("execution", "0288_subnode_journal_primary_key_state"),
			("execution", "0289_journal_and_egress_constraint_state"),
			("execution", "0290_remote_preview_read_locks"),
			("execution", "0291_journal_tenant_roots"),
			("execution", "0292_egress_service_version"),
			("execution", "0293_egress_attachment_deadline"),
			("execution", "0294_task_layer_captures"),
			("execution", "0295_task_layer_captures_state"),
			("execution", "0296_tenant_references"),
			("execution", "0297_task_layer_storage"),
			("execution", "0298_merge_topology_and_model_relations"),
			("execution", "0299_task_layer_preservation_blocked"),
			("execution", "0247_external_agent_exchange_tenant"),
			("execution", "0300_merge_topology_and_external_agent_tenant"),
			("execution", "0301_layer_capture_relation"),
			("execution", "0302_egress_credential_relations"),
			("execution", "0303_provider_usage"),
			("execution", "0304_provider_usage_state"),
			("execution", "0303_context_journals"),
			("execution", "0303_task_pod_base_update"),
			("execution", "0304_context_journals_state"),
			("execution", "0301_task_layer_state_machines"),
			("execution", "0302_task_layer_state_machines_state"),
			("execution", "0303_task_layer_copy_and_fold"),
			("execution", "0304_task_layer_copy_and_fold_state"),
			("execution", "0305_event_publication"),
			("execution", "0306_upload_transfer_leases"),
			("execution", "0307_placement_wait_indexes"),
			("execution", "0308_placement_wait_fence"),
			("execution", "0303_cache_diagnostics"),
			("execution", "0304_cache_retention"),
			("execution", "0309_merge_placement_and_cache"),
			("execution", "0310_ask_delivery"),
			("execution", "0310_merge_placement_and_journals"),
			("execution", "0310_merge_task_pod_base_update"),
			("execution", "0310_run_causes"),
			("execution", "0311_run_leases"),
			("execution", "0312_run_inbox_heads"),
			("execution", "0313_card_heads"),
			("execution", "0314_settle_requests"),
			("execution", "0315_trigger_locks"),
			("execution", "0316_card_effects"),
			("execution", "0317_run_interventions"),
			("execution", "0318_merge_runner_and_card_writer"),
			("execution", "0319_merge_interventions_and_runner"),
			("execution", "0320_merge_ask_delivery"),
			("execution", "0321_merge_context_journals"),
			("execution", "0322_merge_provider_usage"),
			("execution", "0323_task_settlements"),
			("execution", "0324_external_agent_profile_holds"),
			("execution", "0325_external_agent_profile_holds_state"),
			("execution", "0326_settle_wait_state"),
			("execution", "0327_conductor_request_ledgers"),
			("execution", "0328_blob_deletion_fencing"),
			("execution", "0329_checkpoint_trees"),
			("execution", "0330_checkpoint_trees_state"),
			("execution", "0331_activation_wake_schedule"),
			("execution", "0332_card_judge_requests"),
			("execution", "0333_drive_job_staging"),
			("execution", "0334_drive_job_staging_state"),
			("execution", "0335_journal_maintenance"),
			("execution", "0336_cancelled_failure_delivery_backoff"),
			("execution", "0337_pod_heartbeats"),
			("execution", "0338_staging_claims"),
			("execution", "0339_pinned_definition_locks"),
			("identity", "0110_threads"),
			("identity", "0111_thread_member_policy"),
			("identity", "0112_budget_lineage"),
			("identity", "0113_budget_notice_delivery"),
			("identity", "0114_policy_revision_backfill"),
			("identity", "0115_suspension_resume_refusal"),
			("identity", "0118_mcp_client_sign_in"),
			("identity", "0119_model_approval_scope"),
			("identity", "0120_oauth_client_provider"),
			("identity", "0124_site_signins"),
			("identity", "0125_site_signins_rls"),
			("identity", "0126_site_signins_state"),
			("knowledge", "0058_threads"),
			("knowledge", "0059_threads_state"),
			("knowledge", "0060_engine_job_error_detail"),
			("knowledge", "0061_keyless_openai_compatible"),
			("knowledge", "0062_thread_index_fallback"),
			("knowledge", "0063_deletion_marks"),
			("knowledge", "0064_memory_read_source_lifetime"),
			("federation", "0030_threads"),
			("federation", "0031_transaction_parts"),
			("federation", "0032_transaction_parts_state"),
			("workspaces", "0060_duty_template"),
			("workspaces", "0061_duty_template_check"),
			("workspaces", "0062_task_duty_script"),
			("workspaces", "0063_duty_deliveries"),
			("workspaces", "0064_duty_deliveries_row_level_security"),
			("workspaces", "0065_duty_pending_events"),
			("workspaces", "0066_deleted_duty_flow_ancestry"),
			("workspaces", "0067_task_duty_start"),
			("workspaces", "0068_task_models"),
			("workspaces", "0071_node_scratch_spaces"),
			("workspaces", "0072_default_scratch_index"),
			("workspaces", "0073_thread_scratch_wipes"),
			("workspaces", "0074_conducted_threads"),
			("workspaces", "0075_thread_card_number_index"),
			("workspaces", "0076_thread_topology"),
			("workspaces", "0077_nested_threads"),
			("workspaces", "0078_saved_topology"),
			("workspaces", "0079_duty_topology"),
			("workspaces", "0080_duty_team_choice"),
			("workspaces", "0081_node_handoffs"),
			("workspaces", "0082_nested_threads_state"),
			("workspaces", "0083_thread_root_failed_at"),
			("workspaces", "0084_duty_scratch_space"),
			("workspaces", "0085_conducted_task_plan"),
			("workspaces", "0086_duty_plan_waits"),
			("workspaces", "0087_task_plan_revisions"),
			("workspaces", "0088_node_handoff_cards"),
			("workspaces", "0089_task_plan_node_stops"),
			("workspaces", "0090_nested_task_plan_threads"),
			("workspaces", "0091_thread_queue_limits"),
			("workspaces", "0092_thread_queue_limits_row_level_security"),
			("workspaces", "0093_duty_scratch_space_halt"),
			("workspaces", "0094_task_work_queue_item"),
			("workspaces", "0095_drop_unreadable_topologies"),
			("workspaces", "0096_external_agent_findings_requirements"),
			("workspaces", "0097_playbooks"),
			("workspaces", "0098_duty_playbook_halt"),
			("workspaces", "0136_webhook_secret_version"),
			("workspaces", "0137_merge_webhook_secrets_and_findings"),
			("workspaces", "0138_webhook_secret_deletions"),
			("workspaces", "0139_durable_event_intake"),
			("workspaces", "0140_durable_event_intake_checks"),
			("workspaces", "0141_tenant_references"),
			("workspaces", "0074_task_outcome"),
			("workspaces", "0075_model_relations"),
			("workspaces", "0076_task_directive_requirements"),
			("workspaces", "0142_merge_topology_and_model_relations"),
			(
				"workspaces",
				"0143_merge_topology_and_task_directive_requirements",
			),
			("workspaces", "0144_thread_card_relation"),
			("workspaces", "0145_drop_task_plan_node_stops"),
			("workspaces", "0146_scratch_space_heartbeats"),
			("workspaces", "0147_collections"),
			("workspaces", "0148_collections_row_level_security"),
			("workspaces", "0149_collections_state"),
			("workspaces", "0150_app_aidash_data"),
			("workspaces", "0151_app_aidash_data_row_level_security"),
			("workspaces", "0152_app_aidash_data_state"),
			("workspaces", "0153_merge_heartbeats_and_app_data"),
			("workspaces", "0154_task_abandoned_by_run"),
			("workspaces", "0155_deliverable_lineage_taint"),
			("workspaces", "0156_queue_limit_tombstones"),
			("workspaces", "0157_task_updated_at"),
		])
		.await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let query = Query::select()
		.columns(
			[
				("c", "scratch_space_id"),
				("s", "creator"),
				("s", "node"),
				("s", "last_used_at"),
			]
			.map(|(a, b)| (Alias::new(a), Alias::new(b))),
		)
		.from_as(Alias::new("conversations"), Alias::new("c"))
		.join(
			reinhardt::query::JoinType::InnerJoin,
			reinhardt::query::TableRef::table_alias(Alias::new("scratch_spaces"), Alias::new("s")),
			Expr::col((Alias::new("c"), Alias::new("scratch_space_id")))
				.equals((Alias::new("s"), Alias::new("id"))),
		)
		.and_where(Expr::col((Alias::new("c"), Alias::new("tenant"))).eq("scratch-upgrade"))
		.to_string(PostgresQueryBuilder);
	let rows: Vec<(Uuid, String, String, chrono::DateTime<chrono::Utc>)> =
		sqlx::query_as(&query).fetch_all(&pool).await.unwrap();
	assert_eq!(rows.len(), 2);
	assert_ne!(rows[0].0, rows[1].0);
	assert!(
		rows.iter()
			.all(|(_, creator, assigned_node, last_used)| creator == "alice"
				&& assigned_node == &node
				&& *last_used >= before_backfill)
	);
	let settings = Query::select()
		.column(Alias::new("settings"))
		.from(Alias::new("scratch_space_settings"))
		.and_where(Expr::col(Alias::new("tenant")).eq("scratch-upgrade"))
		.to_string(PostgresQueryBuilder);
	let values: Vec<(serde_json::Value,)> =
		sqlx::query_as(&settings).fetch_all(&pool).await.unwrap();
	assert_eq!(values.len(), 2);
	assert!(values.iter().all(|(value,)| *value
		== aidash_server::apps::workspaces::services::migration_backfill::legacy_settings()));
	let nullable = Query::select()
		.column(Alias::new("is_nullable"))
		.from((Alias::new("information_schema"), Alias::new("columns")))
		.and_where(Expr::col(Alias::new("table_schema")).eq("public"))
		.and_where(Expr::col(Alias::new("table_name")).eq("conversations"))
		.and_where(Expr::col(Alias::new("column_name")).eq("scratch_space_id"))
		.to_string(PostgresQueryBuilder);
	let (nullable,): (String,) = sqlx::query_as(&nullable).fetch_one(&pool).await.unwrap();
	assert_eq!(nullable, "NO");
}

#[rstest]
#[tokio::test]
async fn existing_workspace_receives_scratch_space_owned_by_its_creator(
	#[future] fresh_database: MigrationFixture,
) {
	let fixture = fresh_database.await;
	fixture
		.migrate_before_goals(&[
			("workspaces", "0024_workspace_scratch_space"),
			("workspaces", "0025_scratch_workspace_model_state"),
			("workspaces", "0026_scratch_binding_indexes"),
			("workspaces", "0027_task_journal_range"),
			("workspaces", "0028_attachment_description"),
			("workspaces", "0029_schedules"),
			("workspaces", "0030_schedules_row_level_security"),
			("workspaces", "0031_schedules_model_state"),
			("workspaces", "0032_duties"),
			("workspaces", "0033_duty_checks"),
			("workspaces", "0034_duties_state"),
			("workspaces", "0035_duty_triggers"),
			("workspaces", "0036_duty_triggers_row_level_security"),
			("workspaces", "0037_duty_triggers_state"),
			("workspaces", "0038_task_duty"),
			("workspaces", "0039_duty_scripts"),
			("workspaces", "0040_duty_scripts_row_level_security"),
			("workspaces", "0041_duty_scripts_state"),
			("workspaces", "0043_duty_trigger_from_node"),
			("workspaces", "0044_duty_trigger_node_event_check"),
			("workspaces", "0047_duty_creating_task"),
			("workspaces", "0049_threads"),
			("workspaces", "0050_threads_state"),
			("execution", "0148_threads"),
			("execution", "0149_threads_state"),
			("execution", "0150_task_executions"),
			("execution", "0151_task_executions_state"),
			("execution", "0152_stint_leases"),
			("execution", "0153_area_queue_sleep"),
			("execution", "0154_worker_stints"),
			("execution", "0155_model_calls"),
			("execution", "0156_model_call_state"),
			("execution", "0157_stdio_session_recheck"),
			("execution", "0160_stdio_session_model_state"),
			("execution", "0161_generation_subnode_cleanup"),
			("execution", "0162_scope_host_debits"),
			("execution", "0163_scope_host_debit_state"),
			("execution", "0164_model_call_recovery"),
			("execution", "0165_background_time_limit"),
			("execution", "0166_scope_connection_debits"),
			("execution", "0167_activation_stream_position"),
			("execution", "0168_activation_stream_model_state"),
			("execution", "0169_auxiliary_dispatch_deployment"),
			("execution", "0170_setting_requests"),
			("execution", "0171_setting_requests_state"),
			("execution", "0172_artifact_file_retention"),
			("execution", "0185_handover_previews"),
			("execution", "0186_handover_previews_state"),
			("execution", "0187_plugin_data_file_count"),
			("execution", "0197_unorder_runs"),
			("execution", "0198_unordered_run_bindings"),
			("execution", "0199_unpin_live_previews"),
			("execution", "0200_detach_run_area_bindings"),
			("execution", "0201_retire_area_holds"),
			("execution", "0202_tus_uploads"),
			("execution", "0203_tus_upload_model_state"),
			("execution", "0204_drive_copy_contract"),
			("execution", "0205_capacity_limits"),
			("execution", "0206_capacity_limits_state"),
			("execution", "0207_dependency_outages"),
			("execution", "0208_dependency_outages_state"),
			("execution", "0220_drive_read_dependencies"),
			("execution", "0221_drive_read_dependencies_state"),
			("execution", "0225_task_execution_pods"),
			("execution", "0226_task_execution_pod_state"),
			("execution", "0235_task_layer_fold"),
			("execution", "0236_task_layer_fold_state"),
			("execution", "0237_completion_fold_leftovers"),
			("execution", "0238_completion_fold_leftovers_state"),
			("execution", "0209_reopen_judge"),
			("execution", "0210_conducted_members"),
			("execution", "0211_question_recipient"),
			("execution", "0212_conducted_members_state"),
			("execution", "0213_addressed_question_run_scope"),
			("execution", "0239_merge_topology_and_task_layers"),
			("execution", "0239_completion_attachment_limits"),
			("execution", "0240_generation_actual_usage"),
			("execution", "0241_generation_actual_usage_state"),
			("execution", "0242_external_agent_history"),
			("execution", "0243_external_agent_history_state"),
			("execution", "0244_external_agent_sign_in"),
			("execution", "0245_external_agent_sign_in_state"),
			("execution", "0246_model_relations"),
			("execution", "0246_merge_topology_and_actual_usage"),
			("execution", "0247_task_layer_sources"),
			("execution", "0248_task_layer_release"),
			("execution", "0249_task_capacity_waits"),
			("execution", "0250_invocation_unrecorded"),
			("execution", "0251_invocation_unrecorded_state"),
			("execution", "0252_task_layer_unsaved"),
			("execution", "0253_inference_attempt_throttle"),
			("execution", "0254_task_pod_reservation"),
			("execution", "0255_task_capacity_wait_kind"),
			("execution", "0256_subnode_journal"),
			("execution", "0274_execution_cell_keys"),
			("execution", "0275_merge_subnode_journal_and_cells"),
			("execution", "0284_workload_egress_credentials"),
			("execution", "0285_gateway_row_locks"),
			("execution", "0286_merge_collaboration_execution_heads"),
			("execution", "0287_subnode_journal_index_state"),
			("execution", "0288_subnode_journal_primary_key_state"),
			("execution", "0289_journal_and_egress_constraint_state"),
			("execution", "0290_remote_preview_read_locks"),
			("execution", "0291_journal_tenant_roots"),
			("execution", "0292_egress_service_version"),
			("execution", "0293_egress_attachment_deadline"),
			("execution", "0294_task_layer_captures"),
			("execution", "0295_task_layer_captures_state"),
			("execution", "0296_tenant_references"),
			("execution", "0297_task_layer_storage"),
			("execution", "0298_merge_topology_and_model_relations"),
			("execution", "0299_task_layer_preservation_blocked"),
			("execution", "0247_external_agent_exchange_tenant"),
			("execution", "0300_merge_topology_and_external_agent_tenant"),
			("execution", "0301_layer_capture_relation"),
			("execution", "0302_egress_credential_relations"),
			("execution", "0303_provider_usage"),
			("execution", "0304_provider_usage_state"),
			("execution", "0303_context_journals"),
			("execution", "0303_task_pod_base_update"),
			("execution", "0304_context_journals_state"),
			("execution", "0301_task_layer_state_machines"),
			("execution", "0302_task_layer_state_machines_state"),
			("execution", "0303_task_layer_copy_and_fold"),
			("execution", "0304_task_layer_copy_and_fold_state"),
			("execution", "0305_event_publication"),
			("execution", "0306_upload_transfer_leases"),
			("execution", "0307_placement_wait_indexes"),
			("execution", "0308_placement_wait_fence"),
			("execution", "0303_cache_diagnostics"),
			("execution", "0304_cache_retention"),
			("execution", "0309_merge_placement_and_cache"),
			("execution", "0310_ask_delivery"),
			("execution", "0310_merge_placement_and_journals"),
			("execution", "0310_merge_task_pod_base_update"),
			("execution", "0310_run_causes"),
			("execution", "0311_run_leases"),
			("execution", "0312_run_inbox_heads"),
			("execution", "0313_card_heads"),
			("execution", "0314_settle_requests"),
			("execution", "0315_trigger_locks"),
			("execution", "0316_card_effects"),
			("execution", "0317_run_interventions"),
			("execution", "0318_merge_runner_and_card_writer"),
			("execution", "0319_merge_interventions_and_runner"),
			("execution", "0320_merge_ask_delivery"),
			("execution", "0321_merge_context_journals"),
			("execution", "0322_merge_provider_usage"),
			("execution", "0323_task_settlements"),
			("execution", "0324_external_agent_profile_holds"),
			("execution", "0325_external_agent_profile_holds_state"),
			("execution", "0326_settle_wait_state"),
			("execution", "0327_conductor_request_ledgers"),
			("execution", "0328_blob_deletion_fencing"),
			("execution", "0329_checkpoint_trees"),
			("execution", "0330_checkpoint_trees_state"),
			("execution", "0331_activation_wake_schedule"),
			("execution", "0332_card_judge_requests"),
			("execution", "0333_drive_job_staging"),
			("execution", "0334_drive_job_staging_state"),
			("execution", "0335_journal_maintenance"),
			("execution", "0336_cancelled_failure_delivery_backoff"),
			("execution", "0337_pod_heartbeats"),
			("execution", "0338_staging_claims"),
			("execution", "0339_pinned_definition_locks"),
			("identity", "0110_threads"),
			("identity", "0111_thread_member_policy"),
			("identity", "0112_budget_lineage"),
			("identity", "0113_budget_notice_delivery"),
			("identity", "0114_policy_revision_backfill"),
			("identity", "0115_suspension_resume_refusal"),
			("identity", "0118_mcp_client_sign_in"),
			("identity", "0119_model_approval_scope"),
			("identity", "0120_oauth_client_provider"),
			("identity", "0124_site_signins"),
			("identity", "0125_site_signins_rls"),
			("identity", "0126_site_signins_state"),
			("knowledge", "0058_threads"),
			("knowledge", "0059_threads_state"),
			("knowledge", "0060_engine_job_error_detail"),
			("knowledge", "0061_keyless_openai_compatible"),
			("knowledge", "0062_thread_index_fallback"),
			("knowledge", "0063_deletion_marks"),
			("knowledge", "0064_memory_read_source_lifetime"),
			("federation", "0030_threads"),
			("federation", "0031_transaction_parts"),
			("federation", "0032_transaction_parts_state"),
			("workspaces", "0060_duty_template"),
			("workspaces", "0061_duty_template_check"),
			("workspaces", "0062_task_duty_script"),
			("workspaces", "0063_duty_deliveries"),
			("workspaces", "0064_duty_deliveries_row_level_security"),
			("workspaces", "0065_duty_pending_events"),
			("workspaces", "0066_deleted_duty_flow_ancestry"),
			("workspaces", "0067_task_duty_start"),
			("workspaces", "0068_task_models"),
			("workspaces", "0071_node_scratch_spaces"),
			("workspaces", "0072_default_scratch_index"),
			("workspaces", "0073_thread_scratch_wipes"),
			("workspaces", "0074_conducted_threads"),
			("workspaces", "0075_thread_card_number_index"),
			("workspaces", "0076_thread_topology"),
			("workspaces", "0077_nested_threads"),
			("workspaces", "0078_saved_topology"),
			("workspaces", "0079_duty_topology"),
			("workspaces", "0080_duty_team_choice"),
			("workspaces", "0081_node_handoffs"),
			("workspaces", "0082_nested_threads_state"),
			("workspaces", "0083_thread_root_failed_at"),
			("workspaces", "0084_duty_scratch_space"),
			("workspaces", "0085_conducted_task_plan"),
			("workspaces", "0086_duty_plan_waits"),
			("workspaces", "0087_task_plan_revisions"),
			("workspaces", "0088_node_handoff_cards"),
			("workspaces", "0089_task_plan_node_stops"),
			("workspaces", "0090_nested_task_plan_threads"),
			("workspaces", "0091_thread_queue_limits"),
			("workspaces", "0092_thread_queue_limits_row_level_security"),
			("workspaces", "0093_duty_scratch_space_halt"),
			("workspaces", "0094_task_work_queue_item"),
			("workspaces", "0095_drop_unreadable_topologies"),
			("workspaces", "0096_external_agent_findings_requirements"),
			("workspaces", "0097_playbooks"),
			("workspaces", "0098_duty_playbook_halt"),
			("workspaces", "0136_webhook_secret_version"),
			("workspaces", "0137_merge_webhook_secrets_and_findings"),
			("workspaces", "0138_webhook_secret_deletions"),
			("workspaces", "0139_durable_event_intake"),
			("workspaces", "0140_durable_event_intake_checks"),
			("workspaces", "0141_tenant_references"),
			("workspaces", "0074_task_outcome"),
			("workspaces", "0075_model_relations"),
			("workspaces", "0076_task_directive_requirements"),
			("workspaces", "0142_merge_topology_and_model_relations"),
			(
				"workspaces",
				"0143_merge_topology_and_task_directive_requirements",
			),
			("workspaces", "0144_thread_card_relation"),
			("workspaces", "0145_drop_task_plan_node_stops"),
			("workspaces", "0146_scratch_space_heartbeats"),
			("workspaces", "0147_collections"),
			("workspaces", "0148_collections_row_level_security"),
			("workspaces", "0149_collections_state"),
			("workspaces", "0150_app_aidash_data"),
			("workspaces", "0151_app_aidash_data_row_level_security"),
			("workspaces", "0152_app_aidash_data_state"),
			("workspaces", "0153_merge_heartbeats_and_app_data"),
			("workspaces", "0154_task_abandoned_by_run"),
			("workspaces", "0155_deliverable_lineage_taint"),
			("workspaces", "0156_queue_limit_tombstones"),
			("workspaces", "0157_task_updated_at"),
		])
		.await;
	fixture.tenant_root("scratch-workspace-upgrade").await;
	let tenant = "scratch-workspace-upgrade";
	let workspace = Uuid::new_v4();
	let node = aidash_domain::nodes::NodeName::derived(tenant).to_string();
	let insert = Query::insert()
		.into_table(Alias::new("workspaces"))
		.columns(["id", "tenant", "node", "title", "goal", "state", "revision"].map(Alias::new))
		.values_panic::<_, reinhardt::query::Value>([
			workspace.into(),
			tenant.into(),
			node.clone().into(),
			"Old workspace".into(),
			"Upgrade".into(),
			json!({}).into(),
			0_i64.into(),
		])
		.to_string(PostgresQueryBuilder);
	fixture.connection.execute(&insert, vec![]).await.unwrap();
	let bundle = Query::insert()
		.into_table(Alias::new("authorization_bundles"))
		.columns(["tenant", "revision", "document"].map(Alias::new))
		.values_panic::<_, reinhardt::query::Value>([tenant.into(), 1_i64.into(), json!({}).into()])
		.to_string(PostgresQueryBuilder);
	fixture.connection.execute(&bundle, vec![]).await.unwrap();
	let owner = Query::insert()
		.into_table(Alias::new("authorization_workspaces"))
		.columns(["workspace_id", "tenant", "owner_subject"].map(Alias::new))
		.values_panic::<_, reinhardt::query::Value>([
			workspace.into(),
			tenant.into(),
			"alice".into(),
		])
		.to_string(PostgresQueryBuilder);
	fixture.connection.execute(&owner, vec![]).await.unwrap();
	// A Workspace without an owner record falls back to the earliest Task.
	let task_workspace = Uuid::new_v4();
	let insert = Query::insert()
		.into_table(Alias::new("workspaces"))
		.columns(["id", "tenant", "node", "title", "goal", "state", "revision"].map(Alias::new))
		.values_panic::<_, reinhardt::query::Value>([
			task_workspace.into(),
			tenant.into(),
			node.clone().into(),
			"Task workspace".into(),
			"Upgrade".into(),
			json!({}).into(),
			0_i64.into(),
		])
		.to_string(PostgresQueryBuilder);
	fixture.connection.execute(&insert, vec![]).await.unwrap();
	let migration_pool = aidash_server::database::native::Pool::from(
		fixture.connection.clone().into_postgres().unwrap(),
	);
	for (creator, created_at) in [
		("early", "2020-01-01T00:00:00Z"),
		("late", "2021-01-01T00:00:00Z"),
	] {
		let task_id = Uuid::new_v4();
		let created_at = chrono::DateTime::parse_from_rfc3339(created_at)
			.unwrap()
			.with_timezone(&chrono::Utc);
		let mut tx = migration_pool
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
		aidash_server::database::lock_order::execute_fresh_row(
			&mut *tx,
			aidash_server::database::lock_order::LockResource::Tasks,
			aidash_server::database::lock_order::LockKey::Uuid(task_id),
			None,
			|insert| {
				insert
					.columns(
						[
							"id",
							"tenant",
							"workspace_id",
							"title",
							"description",
							"created_by",
							"created_at",
						]
						.map(Alias::new),
					)
					.values_panic::<_, reinhardt::query::Value>([
						task_id.into(),
						tenant.into(),
						task_workspace.into(),
						"Task".into(),
						"Upgrade".into(),
						creator.into(),
						created_at.into(),
					]);
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}

	// A conversation-created Workspace receives its own space and binds all conversations to it.
	let conversation_workspace = Uuid::new_v4();
	let existing_space = fixture.scratch_space(tenant).await;
	let sql = Query::insert()
		.into_table(Alias::new("workspaces"))
		.columns(["id", "tenant", "node", "title", "goal", "state", "revision"].map(Alias::new))
		.values_panic::<_, reinhardt::query::Value>([
			conversation_workspace.into(),
			tenant.into(),
			node.clone().into(),
			"Conversation".into(),
			"Upgrade".into(),
			json!({}).into(),
			0_i64.into(),
		])
		.to_string(PostgresQueryBuilder);
	fixture.connection.execute(&sql, vec![]).await.unwrap();
	let other_space = fixture.scratch_space(tenant).await;
	for (selected, created_at) in [
		(existing_space, "2020-01-01T00:00:00Z"),
		(other_space, "2021-01-01T00:00:00Z"),
	] {
		let sql = Query::insert()
			.into_table(Alias::new("conversations"))
			.columns(
				[
					"id",
					"tenant",
					"workspace_id",
					"scratch_space_id",
					"target",
					"target_kind",
					"created_by",
					"created_at",
				]
				.map(Alias::new),
			)
			.values_panic::<_, reinhardt::query::Value>([
				Uuid::new_v4().into(),
				tenant.into(),
				conversation_workspace.into(),
				selected.into(),
				"assistant".into(),
				"agent".into(),
				"carol".into(),
				chrono::DateTime::parse_from_rfc3339(created_at)
					.unwrap()
					.with_timezone(&chrono::Utc)
					.into(),
			])
			.to_string(PostgresQueryBuilder);
		fixture.connection.execute(&sql, vec![]).await.unwrap();
	}

	// Observe the historical per-Thread bindings before the Node Scratch cutover.
	fixture
		.migrate_excluding(&[
			("workspaces", "0071_node_scratch_spaces"),
			("workspaces", "0072_default_scratch_index"),
			("workspaces", "0073_thread_scratch_wipes"),
			("workspaces", "0074_conducted_threads"),
			("workspaces", "0075_thread_card_number_index"),
			("workspaces", "0076_thread_topology"),
			("workspaces", "0077_nested_threads"),
			("workspaces", "0078_saved_topology"),
			("workspaces", "0079_duty_topology"),
			("workspaces", "0080_duty_team_choice"),
			("workspaces", "0081_node_handoffs"),
			("workspaces", "0082_nested_threads_state"),
			("workspaces", "0083_thread_root_failed_at"),
			("workspaces", "0084_duty_scratch_space"),
			("workspaces", "0085_conducted_task_plan"),
			("workspaces", "0086_duty_plan_waits"),
			("workspaces", "0087_task_plan_revisions"),
			("workspaces", "0088_node_handoff_cards"),
			("workspaces", "0089_task_plan_node_stops"),
			("workspaces", "0090_nested_task_plan_threads"),
			("workspaces", "0091_thread_queue_limits"),
			("workspaces", "0092_thread_queue_limits_row_level_security"),
			("workspaces", "0093_duty_scratch_space_halt"),
			("workspaces", "0094_task_work_queue_item"),
			("workspaces", "0095_drop_unreadable_topologies"),
			("workspaces", "0096_external_agent_findings_requirements"),
			("workspaces", "0097_playbooks"),
			("workspaces", "0098_duty_playbook_halt"),
			("workspaces", "0136_webhook_secret_version"),
			("workspaces", "0137_merge_webhook_secrets_and_findings"),
			("workspaces", "0138_webhook_secret_deletions"),
			("workspaces", "0139_durable_event_intake"),
			("workspaces", "0140_durable_event_intake_checks"),
			("workspaces", "0141_tenant_references"),
			("workspaces", "0074_task_outcome"),
			("workspaces", "0075_model_relations"),
			("workspaces", "0076_task_directive_requirements"),
			("workspaces", "0142_merge_topology_and_model_relations"),
			(
				"workspaces",
				"0143_merge_topology_and_task_directive_requirements",
			),
			("workspaces", "0144_thread_card_relation"),
			("workspaces", "0145_drop_task_plan_node_stops"),
			("workspaces", "0146_scratch_space_heartbeats"),
			("workspaces", "0147_collections"),
			("workspaces", "0148_collections_row_level_security"),
			("workspaces", "0149_collections_state"),
			("workspaces", "0150_app_aidash_data"),
			("workspaces", "0151_app_aidash_data_row_level_security"),
			("workspaces", "0152_app_aidash_data_state"),
			("workspaces", "0153_merge_heartbeats_and_app_data"),
			("workspaces", "0154_task_abandoned_by_run"),
			("workspaces", "0155_deliverable_lineage_taint"),
			("workspaces", "0156_queue_limit_tombstones"),
			("workspaces", "0157_task_updated_at"),
		])
		.await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let sql = Query::select()
		.columns(
			[
				("w", "scratch_space_id"),
				("w", "created_by"),
				("s", "creator"),
				("s", "node"),
			]
			.map(|(table, column)| (Alias::new(table), Alias::new(column))),
		)
		.from_as(Alias::new("threads"), Alias::new("w"))
		.join(
			reinhardt::query::JoinType::InnerJoin,
			reinhardt::query::TableRef::table_alias(Alias::new("scratch_spaces"), Alias::new("s")),
			Expr::col((Alias::new("w"), Alias::new("scratch_space_id")))
				.equals((Alias::new("s"), Alias::new("id"))),
		)
		.and_where(Expr::col((Alias::new("w"), Alias::new("id"))).eq(Expr::value(workspace)))
		.to_string(PostgresQueryBuilder);
	let (_, starter, creator, assigned_node): (Uuid, String, String, String) =
		sqlx::query_as(&sql).fetch_one(&pool).await.unwrap();
	assert_eq!(
		(starter.as_str(), creator.as_str(), assigned_node.as_str()),
		("alice", "alice", node.as_str())
	);
	let sql = Query::select()
		.column(Alias::new("created_by"))
		.from(Alias::new("threads"))
		.and_where(Expr::col("id").eq(Expr::value(task_workspace)))
		.to_string(PostgresQueryBuilder);
	let (task_starter,): (String,) = sqlx::query_as(&sql).fetch_one(&pool).await.unwrap();
	assert_eq!(task_starter, "early");
	let sql = Query::select()
		.columns(["scratch_space_id", "created_by"].map(Alias::new))
		.from(Alias::new("threads"))
		.and_where(Expr::col("id").eq(Expr::value(conversation_workspace)))
		.to_string(PostgresQueryBuilder);
	let (selected, conversation_starter): (Uuid, String) =
		sqlx::query_as(&sql).fetch_one(&pool).await.unwrap();
	assert_eq!(conversation_starter, "carol");
	let sql = Query::select()
		.column(Alias::new("creator"))
		.from(Alias::new("scratch_spaces"))
		.and_where(Expr::col("id").eq(Expr::value(selected)))
		.to_string(PostgresQueryBuilder);
	let (selected_creator,): (String,) = sqlx::query_as(&sql).fetch_one(&pool).await.unwrap();
	assert_eq!(selected_creator, "carol");
	let sql = Query::select()
		.column(Alias::new("settings"))
		.from(Alias::new("scratch_space_settings"))
		.and_where(Expr::col("space_id").eq(Expr::value(selected)))
		.to_string(PostgresQueryBuilder);
	let (settings,): (serde_json::Value,) = sqlx::query_as(&sql).fetch_one(&pool).await.unwrap();
	assert_eq!(
		settings,
		aidash_server::apps::workspaces::services::migration_backfill::legacy_settings()
	);
	assert_ne!(selected, existing_space);
	assert_ne!(selected, other_space);
	let old_spaces = Query::select()
		.column(Alias::new("id"))
		.from(Alias::new("scratch_spaces"))
		.and_where(Expr::col("id").is_in([existing_space, other_space].map(Expr::value)))
		.to_string(PostgresQueryBuilder);
	let remaining: Vec<(Uuid,)> = sqlx::query_as(&old_spaces).fetch_all(&pool).await.unwrap();
	assert!(
		remaining.is_empty(),
		"the superseded conversation spaces must be removed"
	);
	let sql = Query::select()
		.column(Alias::new("scratch_space_id"))
		.from(Alias::new("conversations"))
		.and_where(Expr::col("thread_id").eq(Expr::value(conversation_workspace)))
		.to_string(PostgresQueryBuilder);
	let bindings: Vec<(Uuid,)> = sqlx::query_as(&sql).fetch_all(&pool).await.unwrap();
	assert_eq!(bindings.len(), 2);
	assert!(bindings.iter().all(|(id,)| *id == selected));
	for column in ["scratch_space_id", "created_by"] {
		let sql = Query::select()
			.column(Alias::new("is_nullable"))
			.from((Alias::new("information_schema"), Alias::new("columns")))
			.and_where(Expr::col("table_schema").eq("public"))
			.and_where(Expr::col("table_name").eq("threads"))
			.and_where(Expr::col("column_name").eq(column))
			.to_string(PostgresQueryBuilder);
		let (nullable,): (String,) = sqlx::query_as(&sql).fetch_one(&pool).await.unwrap();
		assert_eq!(nullable, "NO", "{column}");
	}
}

#[rstest]
#[tokio::test]
async fn scope_egress_rows_are_tenant_bound_and_purged_with_the_node(
	#[future] fresh_database: MigrationFixture,
) {
	let fixture = fresh_database.await;
	fixture.migrate().await;
	fixture.tenant_root("acme").await;
	fixture.tenant_root("beta").await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let node = aidash_domain::nodes::NodeName::derived("acme").to_string();
	let other_node = aidash_domain::nodes::NodeName::derived("beta").to_string();
	let indexes: Vec<String> = sqlx::query_scalar("SELECT indexdef FROM pg_indexes WHERE tablename IN ('egress_scope_connections', 'egress_scope_events')").fetch_all(&pool).await.unwrap();
	assert!(
		indexes
			.iter()
			.any(|definition| definition.contains("egress_scope_connections")
				&& definition.contains("(tenant, node, scope_id)"))
	);
	assert!(
		indexes
			.iter()
			.any(|definition| definition.contains("egress_scope_events")
				&& definition.contains("(tenant, node, scope_id)"))
	);
	assert!(
		indexes
			.iter()
			.any(|definition| definition.contains("egress_scope_events")
				&& definition.contains("delivered_at IS NULL"))
	);
	let scope = Uuid::new_v4();
	sqlx::query("INSERT INTO egress_scope_state (scope_id, tenant, node) VALUES ($1, 'acme', $2)")
		.bind(scope)
		.bind(&node)
		.execute(&pool)
		.await
		.unwrap();
	sqlx::query("INSERT INTO egress_scope_daily (id, tenant, node, scope_id, day, service, sent_bytes, received_bytes) VALUES ($1, 'acme', $2, $3, CURRENT_DATE::text, '', 1, 2)")
		.bind(Uuid::new_v4()).bind(&node).bind(scope).execute(&pool).await.unwrap();
	let foreign = sqlx::query("INSERT INTO egress_scope_daily (id, tenant, node, scope_id, day, service, sent_bytes, received_bytes) VALUES ($1, 'beta', $2, $3, CURRENT_DATE::text, '', 1, 2)")
		.bind(Uuid::new_v4()).bind(&other_node).bind(scope).execute(&pool).await;
	assert!(
		foreign.is_err(),
		"a different Tenant cannot refer to the scope"
	);
	sqlx::query("INSERT INTO egress_scope_connections (id, tenant, node, scope_id, host, port, sent_bytes, received_bytes, duration_ms, outcome, created_at, charged_sent, charged_received) VALUES ($1, 'acme', $2, $3, 'example.com', 443, 1, 2, 3, 'completed', now(), 4, 5)")
		.bind(Uuid::new_v4()).bind(&node).bind(scope).execute(&pool).await.unwrap();
	sqlx::query("INSERT INTO egress_scope_connections (id, tenant, node, scope_id, host, port, sent_bytes, received_bytes, duration_ms, outcome, created_at) VALUES ($1, 'acme', $2, $3, 'example.com', 0, 0, 0, 0, 'invalid_proxy_target', now())")
		.bind(Uuid::new_v4()).bind(&node).bind(scope).execute(&pool).await.unwrap();
	let invalid_completed = sqlx::query("INSERT INTO egress_scope_connections (id, tenant, node, scope_id, host, port, sent_bytes, received_bytes, duration_ms, outcome, created_at) VALUES ($1, 'acme', $2, $3, 'example.com', 0, 0, 0, 0, 'completed', now())")
		.bind(Uuid::new_v4()).bind(&node).bind(scope).execute(&pool).await;
	assert!(
		invalid_completed.is_err(),
		"port zero cannot represent a completed connection"
	);
	sqlx::query("INSERT INTO egress_scope_events (id, tenant, node, scope_id, kind, created_at) VALUES ($1, 'acme', $2, $3, 'many_hosts', now())")
		.bind(Uuid::new_v4()).bind(&node).bind(scope).execute(&pool).await.unwrap();
	sqlx::query("INSERT INTO egress_scope_refusals (id, tenant, node, scope_id, minute, host, reason, count) VALUES ($1, 'acme', $2, $3, date_trunc('minute', now()), 'denied.example', 'egress_host_forbidden', 4)")
		.bind(Uuid::new_v4()).bind(&node).bind(scope).execute(&pool).await.unwrap();
	let empty = sqlx::query("INSERT INTO egress_scope_refusals (id, tenant, node, scope_id, minute, host, reason, count) VALUES ($1, 'acme', $2, $3, now(), '', 'egress_host_forbidden', 0)")
		.bind(Uuid::new_v4()).bind(&node).bind(scope).execute(&pool).await;
	assert!(empty.is_err(), "a tally counts at least one connection");
	let receipts: Option<String> =
		sqlx::query_scalar("SELECT to_regclass('egress_scope_host_debits')::text")
			.fetch_one(&pool)
			.await
			.unwrap();
	assert_eq!(receipts, None);
	purge_fixture_node(&pool, "acme", &node).await;
	for table in [
		"egress_scope_state",
		"egress_scope_daily",
		"egress_scope_connections",
		"egress_scope_events",
		"egress_scope_refusals",
	] {
		let count: i64 =
			sqlx::query_scalar(&format!("SELECT count(*) FROM {table} WHERE scope_id = $1"))
				.bind(scope)
				.fetch_one(&pool)
				.await
				.unwrap();
		assert_eq!(count, 0, "{table} survives Node purge");
	}
}

#[rstest]
#[tokio::test]
async fn subnode_provider_migration_accepts_exact_builtin_descriptors_and_reverses(
	#[future] fresh_database: MigrationFixture,
) {
	let fixture = fresh_database.await;
	fixture.migrate().await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let operations = [
		"subnode_create",
		"subnode_task",
		"subnode_add_member",
		"subnode_remove_member",
		"delete_subnode",
		"subnode_message",
	];
	for operation in operations {
		let descriptor = serde_json::to_value(
			aidash_domain::tool::providers::core_descriptor("aidash://fixture", operation).unwrap(),
		)
		.unwrap();
		assert!(
			contract_accepts(
				&pool,
				"aidash_descriptor_is_valid",
				vec![descriptor.clone()]
			)
			.await,
			"{operation}"
		);
		let mut wrong = descriptor;
		wrong["provider"] = json!("core.tasks@1");
		assert!(
			!contract_accepts(&pool, "aidash_descriptor_is_valid", vec![wrong]).await,
			"{operation}"
		);
	}
	let migration =
		FilesystemSource::new(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"))
			.get_migration("registry", "0060_subnode_provider")
			.await
			.unwrap();
	let mut executor =
		reinhardt::db::migrations::DatabaseMigrationExecutor::new(fixture.connection.clone());
	executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap();
	let connection = serde_json::to_value(
		aidash_domain::tool::providers::core_descriptor("aidash://fixture", "connection_request")
			.unwrap(),
	)
	.unwrap();
	assert!(
		contract_accepts(
			&pool,
			"aidash_descriptor_is_valid",
			vec![connection.clone()]
		)
		.await
	);
	let descriptor = serde_json::to_value(
		aidash_domain::tool::providers::core_descriptor("aidash://fixture", "subnode_create")
			.unwrap(),
	)
	.unwrap();
	assert!(
		!contract_accepts(
			&pool,
			"aidash_descriptor_is_valid",
			vec![descriptor.clone()]
		)
		.await
	);
	executor.apply_migrations(&[migration]).await.unwrap();
	assert!(contract_accepts(&pool, "aidash_descriptor_is_valid", vec![descriptor]).await);
	assert!(contract_accepts(&pool, "aidash_descriptor_is_valid", vec![connection]).await);
}

/// A stored descriptor of a Built-in Memory tool that #1981 retired. Its
/// Registry row stays, so the validators must still accept it.
fn retired_memory_descriptor(operation: &str) -> Value {
	json!({
		"registry_deployment": "aidash://fixture",
		"provider": "core.memory@1",
		"operation": operation,
		"default_alias": operation,
		"tier": "builtin",
		"narrow": {},
	})
}

/// Retiring the legacy memory engine (#1981) removes the stored work that
/// nothing can read any more, keeps the Dreaming work beside it, and carries an
/// Agent's removed memory tools over to their successors.
#[rstest]
#[tokio::test]
async fn retiring_legacy_memory_keeps_dreaming_work_and_agent_choices(
	#[future] fresh_database: MigrationFixture,
) {
	let fixture = fresh_database.await;
	fixture
		.migrate_excluding(&[
			("knowledge", "0088_retire_legacy_hindsight"),
			("knowledge", "0089_retire_legacy_hindsight_state"),
			("knowledge", "0090_repair_retired_memory_provenance"),
			("knowledge", "0091_drive_index_relations"),
			("registry", "0136_retire_memory_tools"),
			("registry", "0137_retire_memory_providers_and_normalization"),
			("registry", "0138_retire_exposure_budgets_and_unload"),
		])
		.await;
	fixture.tenant_root("acme").await;
	let pool = PgPool::connect(&fixture.url).await.unwrap();
	// Only the administrator of the Testcontainer may skip the foreign keys of
	// rows this test does not look at.
	sqlx::raw_sql(RETIRED_MEMORY_ROWS)
		.execute(&pool)
		.await
		.unwrap();
	fixture.migrate().await;

	let jobs: Vec<Value> =
		sqlx::query_scalar("SELECT input FROM memory_engine_jobs ORDER BY input->>'kind'")
			.fetch_all(&pool)
			.await
			.unwrap();
	assert_eq!(
		jobs,
		[
			json!({"kind":"closing_run","episode":{"kept":true}}),
			json!({"kind":"versioned_source","episode":{"kept":true}}),
		]
	);
	let entries: Vec<(String, bool, String, bool)> = sqlx::query_as(
		"SELECT e.key, e.deleted, e.source->>'text', p.retired FROM semantic_entries e JOIN semantic_points p ON p.entry_id = e.id ORDER BY e.key",
	)
	.fetch_all(&pool)
	.await
	.unwrap();
	assert_eq!(
		entries,
		[
			("memory-unit:1".to_owned(), true, String::new(), true),
			("note".to_owned(), false, "keep".to_owned(), false),
		]
	);
	let agent_meta: Value = sqlx::query_scalar("SELECT metadata FROM registry WHERE id = 'agent'")
		.fetch_one(&pool)
		.await
		.unwrap();
	assert!(agent_meta.get("binding_normalization").is_none());
	assert_eq!(
		agent_meta["config"]["remove_default"],
		json!(["memory_lookup", "task_create", "memory_edit"])
	);
	assert_eq!(
		agent_meta["config"]["bindings"],
		json!([{"kind": "source", "target": {"registry_deployment": "aidash://fixture", "id": "native-skill-source", "version": "1.0.0"}}])
	);
	let auto_ctx_meta: Value =
		sqlx::query_scalar("SELECT metadata FROM registry WHERE id = 'agent-auto-ctx'")
			.fetch_one(&pool)
			.await
			.unwrap();
	assert_eq!(
		auto_ctx_meta["config"]["bindings"],
		json!([{"kind": "memory", "target": {"registry_deployment": "aidash://fixture", "id": "native-conv-source", "version": "1.0.0"}}])
	);
	let mkt_meta: Value =
		sqlx::query_scalar("SELECT metadata FROM registry WHERE id = 'mkt-agent'")
			.fetch_one(&pool)
			.await
			.unwrap();
	assert_eq!(mkt_meta["config"]["remove_default"], json!(["memory_edit"]));
	assert_eq!(mkt_meta["config"]["bindings"], json!([]));

	// Verify real Agent admission succeeds on migrated regular + Marketplace Agents.
	assert_migrated_agents_admit(
		&pool,
		&[
			("agent", &agent_meta),
			("agent-auto-ctx", &auto_ctx_meta),
			("mkt-agent", &mkt_meta),
		],
	)
	.await;
	// The Conductor gave up only the retired tools. It still looks up documents.
	let conductor: Value = sqlx::query_scalar(
		"SELECT metadata #> '{config,remove_default}' FROM registry WHERE id = 'aidash.conductor' AND version = '0.1.0'",
	)
	.fetch_one(&pool)
	.await
	.unwrap();
	assert_eq!(conductor, json!(["task_create"]));
	// Pre-retirement Personal sources get restricted_threads backfilled (or stay unset to fail closed).
	let ep_threads: Value = sqlx::query_scalar(
		"SELECT metadata->'restricted_threads' FROM memory_sources WHERE id = '00000000-0000-0000-0000-000000000201'::uuid",
	)
	.fetch_one(&pool)
	.await
	.unwrap();
	assert_eq!(
		ep_threads,
		json!([
			"00000000-0000-0000-0000-000000000103",
			"00000000-0000-0000-0000-000000000104",
			"00000000-0000-0000-0000-000000000105"
		])
	);
	let open_threads: Value = sqlx::query_scalar(
		"SELECT metadata->'restricted_threads' FROM memory_sources WHERE id = '00000000-0000-0000-0000-000000000202'::uuid",
	)
	.fetch_one(&pool)
	.await
	.unwrap();
	assert_eq!(open_threads, Value::Null);
	let edit_threads: Value = sqlx::query_scalar(
		"SELECT metadata->'restricted_threads' FROM memory_sources WHERE id = '00000000-0000-0000-0000-000000000203'::uuid",
	)
	.fetch_one(&pool)
	.await
	.unwrap();
	assert_eq!(
		edit_threads,
		json!([
			"00000000-0000-0000-0000-000000000105",
			"00000000-0000-0000-0000-000000000106"
		])
	);
	let unrecoverable_threads: Value = sqlx::query_scalar(
		"SELECT metadata->'restricted_threads' FROM memory_sources WHERE id = '00000000-0000-0000-0000-000000000204'::uuid",
	)
	.fetch_one(&pool)
	.await
	.unwrap();
	assert_eq!(unrecoverable_threads, json!([]));
	let units: Option<String> = sqlx::query_scalar("SELECT to_regclass('memory_units')::text")
		.fetch_one(&pool)
		.await
		.unwrap();
	assert_eq!(units, None);
}

/// Databases that already applied `registry/0136` and `knowledge/0088` (#2003)
/// must receive the provider-retirement, fail-closed provenance backfill, and
/// Drive-prefix edit repair through the new forward migrations `registry/0137`
/// and `knowledge/0090` (applied once and idempotent on re-check).
#[rstest]
#[tokio::test]
async fn retired_memory_closeout_upgrades_already_migrated_database_and_repairs_provenance(
	#[future] fresh_database: MigrationFixture,
) {
	let fixture = fresh_database.await;
	fixture
		.migrate_excluding(&[
			("knowledge", "0090_repair_retired_memory_provenance"),
			("knowledge", "0091_drive_index_relations"),
			("registry", "0137_retire_memory_providers_and_normalization"),
		])
		.await;
	fixture.tenant_root("acme").await;
	let pool = PgPool::connect(&fixture.url).await.unwrap();

	let home_thread = Uuid::parse_str("00000000-0000-0000-0000-000000000301").unwrap();
	let read_thread = Uuid::parse_str("00000000-0000-0000-0000-000000000302").unwrap();
	let drive_read_thread = Uuid::parse_str("00000000-0000-0000-0000-000000000309").unwrap();
	let src_valid = Uuid::parse_str("00000000-0000-0000-0000-000000000311").unwrap();
	let src_malformed_edit = Uuid::parse_str("00000000-0000-0000-0000-000000000312").unwrap();
	let src_malformed_scope = Uuid::parse_str("00000000-0000-0000-0000-000000000313").unwrap();
	let src_prefix_personal = Uuid::parse_str("00000000-0000-0000-0000-000000000314").unwrap();
	let src_prefix_shared = Uuid::parse_str("00000000-0000-0000-0000-000000000315").unwrap();
	let src_drive_read_shared = Uuid::parse_str("00000000-0000-0000-0000-000000000316").unwrap();
	let src_clean_ancestor = Uuid::parse_str("00000000-0000-0000-0000-000000000317").unwrap();
	let src_tainted_rev2 = Uuid::parse_str("00000000-0000-0000-0000-000000000318").unwrap();
	let src_descendant_rev3 = Uuid::parse_str("00000000-0000-0000-0000-000000000319").unwrap();
	let doc_shared = Uuid::parse_str("00000000-0000-0000-0000-000000000322").unwrap();
	let doc_drive_read_shared = Uuid::parse_str("00000000-0000-0000-0000-000000000323").unwrap();
	let doc_lineage = Uuid::parse_str("00000000-0000-0000-0000-000000000324").unwrap();
	let doc_clean_consumer = Uuid::parse_str("00000000-0000-0000-0000-000000000325").unwrap();

	sqlx::raw_sql(RETIRED_MEMORY_UPGRADE_ROWS)
		.execute(&pool)
		.await
		.unwrap();

	// Upgrade applies only the new forward repair migrations, and a second run is a no-op.
	fixture.migrate().await;
	fixture.migrate().await;

	let applied_count: i64 = sqlx::query_scalar(
		"SELECT count(*) FROM reinhardt_migrations WHERE (app, name) IN (('registry','0137_retire_memory_providers_and_normalization'),('knowledge','0090_repair_retired_memory_provenance'))",
	)
	.fetch_one(&pool)
	.await
	.unwrap();
	assert_eq!(applied_count, 2);

	// Retired provider binding and stale binding_normalization are cleared on upgraded Agent.
	let agent_meta: Value =
		sqlx::query_scalar("SELECT metadata FROM registry WHERE id = 'upgraded-agent'")
			.fetch_one(&pool)
			.await
			.unwrap();
	assert!(agent_meta.get("binding_normalization").is_none());
	assert_eq!(agent_meta["config"]["bindings"], json!([]));
	assert_migrated_agents_admit(&pool, &[("upgraded-agent", &agent_meta)]).await;

	// Valid source records both home and read Threads; malformed provenance fails closed as `[]` (never a readable subset or null).
	let valid_threads: Value = sqlx::query_scalar(
		"SELECT metadata->'restricted_threads' FROM memory_sources WHERE id = $1",
	)
	.bind(src_valid)
	.fetch_one(&pool)
	.await
	.unwrap();
	assert_eq!(
		valid_threads,
		json!([home_thread.to_string(), read_thread.to_string()])
	);
	for malformed_id in [src_malformed_edit, src_malformed_scope] {
		let threads: Value = sqlx::query_scalar(
			"SELECT metadata->'restricted_threads' FROM memory_sources WHERE id = $1",
		)
		.bind(malformed_id)
		.fetch_one(&pool)
		.await
		.unwrap();
		assert_eq!(
			threads,
			json!([]),
			"malformed provenance {malformed_id} must fail closed as []"
		);
	}

	// Pre-cutover Drive-prefix Personal edit is reclassified as non-publishable with restricted_threads
	// including Threads recorded in `drive_run_reads`.
	let prefix_personal: Value =
		sqlx::query_scalar("SELECT metadata FROM memory_sources WHERE id = $1")
			.bind(src_prefix_personal)
			.fetch_one(&pool)
			.await
			.unwrap();
	assert_eq!(prefix_personal["publishable"], json!(false));
	assert_eq!(
		prefix_personal["restricted_threads"],
		json!([home_thread.to_string(), drive_read_thread.to_string()])
	);

	// Pre-cutover Drive-prefix shared edit, edits whose Run consumed a tainted
	// Drive file via `drive_run_reads`, and transitive descendant edits on the
	// same document are withdrawn and their shared documents queued for rebuild.
	for src_id in [
		src_prefix_shared,
		src_drive_read_shared,
		src_tainted_rev2,
		src_descendant_rev3,
	] {
		let (shared_status, shared_dnr): (String, bool) =
			sqlx::query_as("SELECT status, do_not_relearn FROM memory_sources WHERE id = $1")
				.bind(src_id)
				.fetch_one(&pool)
				.await
				.unwrap();
		assert_eq!(
			(shared_status.as_str(), shared_dnr),
			("revoked", true),
			"tainted shared edit {src_id} must be revoked"
		);
	}
	for doc_id in [doc_shared, doc_drive_read_shared, doc_lineage] {
		let (doc_revoked, doc_rebuild): (bool, Option<bool>) = sqlx::query_as(
			"SELECT revoked, (metadata->>'rebuild')::boolean FROM memory_documents WHERE id = $1",
		)
		.bind(doc_id)
		.fetch_one(&pool)
		.await
		.unwrap();
		assert_eq!(
			(doc_revoked, doc_rebuild),
			(true, Some(true)),
			"shared document {doc_id} must be revoked and queued for rebuild"
		);
	}

	// An earlier clean shared edit on the same document (rev 1) must NOT be
	// retroactively tainted by a later tainted edit (rev 2), and another shared
	// document depending only on that clean edit must remain intact.
	let (clean_status, clean_dnr): (String, bool) =
		sqlx::query_as("SELECT status, do_not_relearn FROM memory_sources WHERE id = $1")
			.bind(src_clean_ancestor)
			.fetch_one(&pool)
			.await
			.unwrap();
	assert_eq!((clean_status.as_str(), clean_dnr), ("complete", false));
	let clean_doc_revoked: bool =
		sqlx::query_scalar("SELECT revoked FROM memory_documents WHERE id = $1")
			.bind(doc_clean_consumer)
			.fetch_one(&pool)
			.await
			.unwrap();
	assert!(!clean_doc_revoked);

	// Deleting the read Thread (distinct from home Thread) matches the
	// migrated `restricted_threads` containment predicate used by
	// `phase2::fences::delete_inputs`.
	let matched_by_read_thread: Vec<Uuid> = sqlx::query_scalar(
		"SELECT id FROM memory_sources WHERE tenant = 'acme' AND metadata->'restricted_threads' @> jsonb_build_array($1::text)",
	)
	.bind(read_thread.to_string())
	.fetch_all(&pool)
	.await
	.unwrap();
	assert_eq!(matched_by_read_thread, vec![src_valid]);
}
const RETIRED_MEMORY_ROWS: &str = include_str!("migrations/retired_memory_rows.sql");
const RETIRED_MEMORY_UPGRADE_ROWS: &str =
	include_str!("migrations/retired_memory_upgrade_rows.sql");

async fn assert_migrated_agents_admit(pool: &PgPool, agents: &[(&str, &Value)]) {
	use aidash_application::ports::bindings::{BindingCatalog, ProviderCatalog};
	use aidash_domain::registry::{
		Entry, Projection,
		bindings::{QualifiedRef, memory_defaults},
	};
	use aidash_domain::tool::{
		ToolContract,
		providers::{ToolDescriptor, core_descriptor},
	};

	struct MigratedCatalog {
		entries: BTreeMap<QualifiedRef, Entry>,
	}
	#[async_trait::async_trait]
	impl BindingCatalog for MigratedCatalog {
		async fn definition(
			&mut self,
			reference: &QualifiedRef,
		) -> aidash_application::Result<Entry> {
			self.entries
				.get(reference)
				.cloned()
				.ok_or_else(|| aidash_application::Error::NotFound(reference.id.clone()))
		}
		async fn installation(&mut self, _: &Projection) -> aidash_application::Result<()> {
			Ok(())
		}
		async fn source(&mut self, _: &Entry) -> aidash_application::Result<()> {
			Ok(())
		}
	}
	struct StaticProviders;
	impl ProviderCatalog for StaticProviders {
		fn contract(
			&self,
			descriptor: &ToolDescriptor,
			identity: &QualifiedRef,
		) -> aidash_application::Result<ToolContract> {
			Ok(descriptor.declared_contract(identity.clone())?)
		}
		fn implementation(
			&self,
			descriptor: &ToolDescriptor,
		) -> aidash_application::Result<String> {
			Ok(format!("test/{}", descriptor.operation))
		}
	}
	let node = "aidash://fixture";
	let mut entries = BTreeMap::new();
	let mut insert = |entry: Entry| {
		entries.insert(
			QualifiedRef {
				registry_deployment: node.into(),
				id: entry.id.clone(),
				version: entry.version.clone(),
			},
			entry,
		);
	};
	for raw in sqlx::query_scalar::<_, Value>("SELECT metadata FROM registry")
		.fetch_all(pool)
		.await
		.unwrap()
	{
		insert(serde_json::from_value(raw).unwrap());
	}
	insert(aidash_domain::registry::bindings::source_defaults::workspace_observation().unwrap());
	for def in memory_defaults::definitions().unwrap() {
		insert(def);
	}
	for op in aidash_application::registry::system::operations() {
		let desc = core_descriptor(node, op).unwrap();
		let qref = QualifiedRef::builtin(node, op);
		let def = Entry {
			binding_normalization: None,
			installation: None,
			id: qref.id.clone(),
			version: qref.version.clone(),
			kind: "tool".into(),
			name: BTreeMap::from([("en".into(), op.into())]),
			description: BTreeMap::from([("en".into(), op.into())]),
			capabilities: vec![],
			tags: vec![],
			languages: vec![],
			schema: json!({"type": "object"}),
			config: serde_json::to_value(desc).unwrap(),
		};
		if op == "workspace_read" {
			let mut current = def.clone();
			current.version = "1.0.1".into();
			insert(current);
		}
		if op == "apply_patch" {
			let mut current = def.clone();
			current.version = "1.1.0".into();
			insert(current);
		}
		if matches!(op, "file_read" | "file_search" | "attachment_copy") {
			let mut previous = def.clone();
			previous.version = "1.0.0".into();
			insert(previous);
		}
		insert(def);
	}
	let mut catalog = MigratedCatalog { entries };
	for &(id, raw) in agents {
		let entry: Entry = serde_json::from_value(raw.clone()).unwrap();
		let qref = QualifiedRef {
			registry_deployment: node.into(),
			id: id.into(),
			version: "1.0.0".into(),
		};
		let snapshot = aidash_application::registry::bindings::resolve(
			&mut catalog,
			&StaticProviders,
			qref,
			&entry,
			false,
		)
		.await
		.unwrap_or_else(|e| panic!("migrated {id} failed admission: {e}"));
		assert!(
			snapshot
				.bindings
				.iter()
				.any(|b| b.identity.id == memory_defaults::MEMORY_ID),
			"{id} must receive built-in memory"
		);
		assert!(
			snapshot
				.bindings
				.iter()
				.all(|b| b.identity.id != "custom-memory-provider"),
			"{id} must not retain retired custom memory provider"
		);
	}
}

/// #1205 added `aidash.memory_repl` and `aidash.memory_semantic_search`. Their
/// rows outlive the tools, so the descriptor validator must accept both, and
/// reversing the migration must take the acceptance away again.
#[rstest]
#[tokio::test]
async fn memory_query_descriptor_migration_accepts_both_tools_and_reverses(
	#[future] fresh_database: MigrationFixture,
) {
	let fixture = fresh_database.await;
	fixture.migrate().await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let operations = ["memory_repl", "memory_semantic_search"];
	for operation in operations {
		let descriptor = retired_memory_descriptor(operation);
		assert!(
			contract_accepts(
				&pool,
				"aidash_descriptor_is_valid",
				vec![descriptor.clone()]
			)
			.await,
			"{operation}"
		);
		let mut wrong = descriptor;
		wrong["provider"] = json!("core.files@1");
		assert!(
			!contract_accepts(&pool, "aidash_descriptor_is_valid", vec![wrong]).await,
			"{operation}"
		);
	}
	let recall = retired_memory_descriptor("memory_recall");
	assert!(contract_accepts(&pool, "aidash_descriptor_is_valid", vec![recall.clone()]).await);
	let migration =
		FilesystemSource::new(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"))
			.get_migration("registry", "0108_memory_query_descriptors")
			.await
			.unwrap();
	let mut executor =
		reinhardt::db::migrations::DatabaseMigrationExecutor::new(fixture.connection.clone());
	executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap();
	for operation in operations {
		let descriptor = retired_memory_descriptor(operation);
		assert!(
			!contract_accepts(
				&pool,
				"aidash_descriptor_is_valid",
				vec![descriptor.clone()]
			)
			.await,
			"{operation} before its migration"
		);
	}
	assert!(contract_accepts(&pool, "aidash_descriptor_is_valid", vec![recall.clone()]).await);
	executor.apply_migrations(&[migration]).await.unwrap();
	for operation in operations {
		let descriptor = retired_memory_descriptor(operation);
		assert!(
			contract_accepts(&pool, "aidash_descriptor_is_valid", vec![descriptor]).await,
			"{operation} after re-applying its migration"
		);
	}
	assert!(contract_accepts(&pool, "aidash_descriptor_is_valid", vec![recall]).await);
}

#[rstest]
#[tokio::test]
async fn content_store_cutover_discards_only_rows_naming_legacy_objects(
	#[future] fresh_database: MigrationFixture,
) {
	let fixture = fresh_database.await;
	fixture
		.migrate_before_goals(CONTENT_STORE_CUTOVER_MIGRATIONS)
		.await;
	fixture.tenant_root("acme").await;
	let pool = PgPool::connect(&fixture.url).await.unwrap();
	let workspace = Uuid::new_v4();
	let area = Uuid::new_v4();
	let object = Uuid::new_v4();
	let node = aidash_domain::nodes::NodeName::derived("acme").to_string();
	let scratch = fixture.scratch_space("acme").await;
	sqlx::query("INSERT INTO workspaces (id,tenant,node,title,goal,scratch_space_id,created_by) VALUES ($1,'acme',$2,'Migration','Exercise cutover',$3,'alice')")
        .bind(workspace).bind(&node).bind(scratch).execute(&pool).await.unwrap();
	sqlx::query("INSERT INTO core_areas (id,tenant,home_node,agent_id,owner,workspace_id,thread_id,revision,manifest) VALUES ($1,'acme','home','agent','alice',$2,$3,7,'[]')")
        .bind(area).bind(workspace).bind(Uuid::new_v4()).execute(&pool).await.unwrap();
	sqlx::query("INSERT INTO core_objects (id,tenant,kind,digest,size) VALUES ($1,'acme','thread_attachment',$2,1)")
        .bind(object).bind("a".repeat(64)).execute(&pool).await.unwrap();
	let attached = Uuid::new_v4();
	let wav = Uuid::new_v4();
	let inline = Uuid::new_v4();
	for (id, original, rendition) in [
		(attached, Some(object), None),
		(wav, None, Some(object)),
		(inline, None, None),
	] {
		sqlx::query("INSERT INTO channel_attachments (id,tenant,workspace_id,uploaded_by,idempotency_key,filename,media_type,sha256,size_bytes,content,object_id,wav_object_id,wav_sha256,wav_size_bytes) VALUES ($1,'acme',$2,'alice',$3,'file','text/plain',$4,1,$5,$6,$7,$8,$9)")
            .bind(id).bind(workspace).bind(Uuid::new_v4()).bind("a".repeat(64))
            .bind(if original.is_some() { None } else { Some(vec![b'x']) })
            .bind(original).bind(rendition).bind(rendition.map(|_| "b".repeat(64))).bind(rendition.map(|_| 1_i64))
            .execute(&pool).await.unwrap();
	}
	for kind in [
		"reference",
		"transfer_in",
		"transfer_out",
		"collaboration",
		"cleanup",
		"deletion_confirmation",
	] {
		sqlx::query("INSERT INTO core_records (id,tenant,owner,kind,state,data) VALUES ($1,'acme','alice',$2,'ready','{}')")
            .bind(Uuid::new_v4()).bind(kind).execute(&pool).await.unwrap();
	}
	fixture
		.migrate_excluding(&[
			("execution", "0201_retire_area_holds"),
			("execution", "0202_tus_uploads"),
			("execution", "0203_tus_upload_model_state"),
			("execution", "0204_drive_copy_contract"),
			("execution", "0205_capacity_limits"),
			("execution", "0206_capacity_limits_state"),
			("execution", "0207_dependency_outages"),
			("execution", "0208_dependency_outages_state"),
			("execution", "0220_drive_read_dependencies"),
			("execution", "0221_drive_read_dependencies_state"),
			("execution", "0225_task_execution_pods"),
			("execution", "0226_task_execution_pod_state"),
			("execution", "0235_task_layer_fold"),
			("execution", "0236_task_layer_fold_state"),
			("execution", "0237_completion_fold_leftovers"),
			("execution", "0238_completion_fold_leftovers_state"),
			("execution", "0209_reopen_judge"),
			("execution", "0210_conducted_members"),
			("execution", "0211_question_recipient"),
			("execution", "0212_conducted_members_state"),
			("execution", "0213_addressed_question_run_scope"),
			("execution", "0239_merge_topology_and_task_layers"),
			("execution", "0239_completion_attachment_limits"),
			("execution", "0240_generation_actual_usage"),
			("execution", "0241_generation_actual_usage_state"),
			("execution", "0242_external_agent_history"),
			("execution", "0243_external_agent_history_state"),
			("execution", "0244_external_agent_sign_in"),
			("execution", "0245_external_agent_sign_in_state"),
			("execution", "0246_model_relations"),
			("execution", "0246_merge_topology_and_actual_usage"),
			("execution", "0247_task_layer_sources"),
			("execution", "0248_task_layer_release"),
			("execution", "0249_task_capacity_waits"),
			("execution", "0250_invocation_unrecorded"),
			("execution", "0251_invocation_unrecorded_state"),
			("execution", "0252_task_layer_unsaved"),
			("execution", "0253_inference_attempt_throttle"),
			("execution", "0254_task_pod_reservation"),
			("execution", "0255_task_capacity_wait_kind"),
			("execution", "0256_subnode_journal"),
			("execution", "0274_execution_cell_keys"),
			("execution", "0275_merge_subnode_journal_and_cells"),
			("execution", "0284_workload_egress_credentials"),
			("execution", "0285_gateway_row_locks"),
			("execution", "0286_merge_collaboration_execution_heads"),
			("execution", "0287_subnode_journal_index_state"),
			("execution", "0288_subnode_journal_primary_key_state"),
			("execution", "0289_journal_and_egress_constraint_state"),
			("execution", "0290_remote_preview_read_locks"),
			("execution", "0291_journal_tenant_roots"),
			("execution", "0292_egress_service_version"),
			("execution", "0293_egress_attachment_deadline"),
			("execution", "0294_task_layer_captures"),
			("execution", "0295_task_layer_captures_state"),
			("execution", "0296_tenant_references"),
			("execution", "0297_task_layer_storage"),
			("execution", "0298_merge_topology_and_model_relations"),
			("execution", "0299_task_layer_preservation_blocked"),
			("execution", "0247_external_agent_exchange_tenant"),
			("execution", "0300_merge_topology_and_external_agent_tenant"),
			("execution", "0301_layer_capture_relation"),
			("execution", "0302_egress_credential_relations"),
			("execution", "0303_provider_usage"),
			("execution", "0304_provider_usage_state"),
			("execution", "0303_context_journals"),
			("execution", "0303_task_pod_base_update"),
			("execution", "0304_context_journals_state"),
			("execution", "0301_task_layer_state_machines"),
			("execution", "0302_task_layer_state_machines_state"),
			("execution", "0303_task_layer_copy_and_fold"),
			("execution", "0304_task_layer_copy_and_fold_state"),
			("execution", "0305_event_publication"),
			("execution", "0306_upload_transfer_leases"),
			("execution", "0307_placement_wait_indexes"),
			("execution", "0308_placement_wait_fence"),
			("execution", "0303_cache_diagnostics"),
			("execution", "0304_cache_retention"),
			("execution", "0309_merge_placement_and_cache"),
			("execution", "0310_ask_delivery"),
			("execution", "0310_merge_placement_and_journals"),
			("execution", "0310_merge_task_pod_base_update"),
			("execution", "0310_run_causes"),
			("execution", "0311_run_leases"),
			("execution", "0312_run_inbox_heads"),
			("execution", "0313_card_heads"),
			("execution", "0314_settle_requests"),
			("execution", "0315_trigger_locks"),
			("execution", "0316_card_effects"),
			("execution", "0317_run_interventions"),
			("execution", "0318_merge_runner_and_card_writer"),
			("execution", "0319_merge_interventions_and_runner"),
			("execution", "0320_merge_ask_delivery"),
			("execution", "0321_merge_context_journals"),
			("execution", "0322_merge_provider_usage"),
			("execution", "0323_task_settlements"),
			("execution", "0324_external_agent_profile_holds"),
			("execution", "0325_external_agent_profile_holds_state"),
			("execution", "0326_settle_wait_state"),
			("execution", "0327_conductor_request_ledgers"),
			("execution", "0328_blob_deletion_fencing"),
			("execution", "0329_checkpoint_trees"),
			("execution", "0330_checkpoint_trees_state"),
			("execution", "0331_activation_wake_schedule"),
			("execution", "0332_card_judge_requests"),
			("execution", "0333_drive_job_staging"),
			("execution", "0334_drive_job_staging_state"),
			("execution", "0335_journal_maintenance"),
			("execution", "0336_cancelled_failure_delivery_backoff"),
			("execution", "0337_pod_heartbeats"),
			("execution", "0338_staging_claims"),
			("execution", "0339_pinned_definition_locks"),
		])
		.await;
	let surviving: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM channel_attachments ORDER BY id")
		.fetch_all(&pool)
		.await
		.unwrap();
	assert_eq!(surviving, vec![inline]);
	let kinds: Vec<String> = sqlx::query_scalar("SELECT kind FROM core_records ORDER BY kind")
		.fetch_all(&pool)
		.await
		.unwrap();
	assert_eq!(kinds, vec!["deletion_confirmation"]);
	let manifest: serde_json::Value = sqlx::query_scalar(
		"SELECT manifest FROM core_manifest_revisions WHERE tenant='acme' AND area_id=$1 AND revision=7",
	)
	.bind(area)
	.fetch_one(&pool)
	.await
	.unwrap();
	assert_eq!(manifest, json!([]));
	// The reverse also discards rows naming objects created after cutover.
	let current = Uuid::new_v4();
	let new_attachment = Uuid::new_v4();
	let digest = "c".repeat(64);
	sqlx::query("INSERT INTO core_blobs (tenant,digest,size) VALUES ('acme',$1,1)")
		.bind(&digest)
		.execute(&pool)
		.await
		.unwrap();
	sqlx::query("INSERT INTO core_objects (id,tenant,kind,digest,size) VALUES ($1,'acme','thread_attachment',$2,1)")
		.bind(current).bind(&digest).execute(&pool).await.unwrap();
	sqlx::query("INSERT INTO channel_attachments (id,tenant,thread_id,uploaded_by,idempotency_key,filename,media_type,sha256,size_bytes,object_id) VALUES ($1,'acme',$2,'alice',$3,'new','text/plain',$4,1,$5)")
		.bind(new_attachment).bind(workspace).bind(Uuid::new_v4()).bind(&digest).bind(current).execute(&pool).await.unwrap();
	// Reverse precisely the history under test. Restaging the full release
	// adds future descendants to the graph parsed by the rollback planner.
	let mut reverse = deployment::staged_deployment_command(&fixture.url, fixture.directory.path());
	reverse.args(["migrate", "execution", "0112_content_blobs"]);
	let output = tokio::time::timeout(Duration::from_secs(60), reverse.output())
		.await
		.unwrap()
		.unwrap();
	assert!(
		output.status.success(),
		"{}",
		String::from_utf8_lossy(&output.stderr)
	);
	let applied = recorded_keys(&fixture.connection).await;
	assert!(applied.contains(&("execution".into(), "0112_content_blobs".into())));
	assert!(!applied.contains(&("execution".into(), "0113_content_object_references".into())));
	let remaining: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM channel_attachments ORDER BY id")
		.fetch_all(&pool)
		.await
		.unwrap();
	assert_eq!(remaining, vec![inline]);
	let constraints: i64 = sqlx::query_scalar("SELECT count(*) FROM pg_constraint WHERE conrelid='public.core_retention_files'::regclass AND conname IN ('retention_file_size','core_retention_files_hold_file_key','core_retention_files_hold_fkey','core_retention_files_tenant_fkey','core_retention_files_object_fkey')").fetch_one(&pool).await.unwrap();
	assert_eq!(
		constraints, 5,
		"reverse must restore the legacy retention constraints"
	);
	pool.close().await;
}

/// A Working Area stops queuing behind an execution that went to sleep before
/// execution 0153 installed its transition trigger.
#[rstest]
#[tokio::test]
async fn area_queue_sleep_backfills_executions_on_upgrade(
	#[future] fresh_database: MigrationFixture,
) {
	let fixture = fresh_database.await;
	fixture
		.migrate_before_goals(&[
			("execution", "0153_area_queue_sleep"),
			("execution", "0154_worker_stints"),
			("execution", "0155_model_calls"),
			("execution", "0156_model_call_state"),
			("execution", "0157_stdio_session_recheck"),
			("execution", "0160_stdio_session_model_state"),
			("execution", "0161_generation_subnode_cleanup"),
			("execution", "0162_scope_host_debits"),
			("execution", "0163_scope_host_debit_state"),
			("execution", "0164_model_call_recovery"),
			("execution", "0165_background_time_limit"),
			("execution", "0166_scope_connection_debits"),
			("execution", "0167_activation_stream_position"),
			("execution", "0168_activation_stream_model_state"),
			("execution", "0169_auxiliary_dispatch_deployment"),
			("execution", "0170_setting_requests"),
			("execution", "0171_setting_requests_state"),
			("execution", "0172_artifact_file_retention"),
			("execution", "0185_handover_previews"),
			("execution", "0186_handover_previews_state"),
			("execution", "0187_plugin_data_file_count"),
			("execution", "0197_unorder_runs"),
			("execution", "0198_unordered_run_bindings"),
			("execution", "0199_unpin_live_previews"),
			("execution", "0200_detach_run_area_bindings"),
			("execution", "0201_retire_area_holds"),
			("execution", "0202_tus_uploads"),
			("execution", "0203_tus_upload_model_state"),
			("execution", "0204_drive_copy_contract"),
			("execution", "0205_capacity_limits"),
			("execution", "0206_capacity_limits_state"),
			("execution", "0207_dependency_outages"),
			("execution", "0208_dependency_outages_state"),
			("execution", "0220_drive_read_dependencies"),
			("execution", "0221_drive_read_dependencies_state"),
			("execution", "0225_task_execution_pods"),
			("execution", "0226_task_execution_pod_state"),
			("execution", "0235_task_layer_fold"),
			("execution", "0236_task_layer_fold_state"),
			("execution", "0237_completion_fold_leftovers"),
			("execution", "0238_completion_fold_leftovers_state"),
			("execution", "0209_reopen_judge"),
			("execution", "0210_conducted_members"),
			("execution", "0211_question_recipient"),
			("execution", "0212_conducted_members_state"),
			("execution", "0213_addressed_question_run_scope"),
			("execution", "0239_merge_topology_and_task_layers"),
			("execution", "0239_completion_attachment_limits"),
			("execution", "0240_generation_actual_usage"),
			("execution", "0241_generation_actual_usage_state"),
			("execution", "0242_external_agent_history"),
			("execution", "0243_external_agent_history_state"),
			("execution", "0244_external_agent_sign_in"),
			("execution", "0245_external_agent_sign_in_state"),
			("execution", "0246_model_relations"),
			("execution", "0246_merge_topology_and_actual_usage"),
			("execution", "0247_task_layer_sources"),
			("execution", "0248_task_layer_release"),
			("execution", "0249_task_capacity_waits"),
			("execution", "0250_invocation_unrecorded"),
			("execution", "0251_invocation_unrecorded_state"),
			("execution", "0252_task_layer_unsaved"),
			("execution", "0253_inference_attempt_throttle"),
			("execution", "0254_task_pod_reservation"),
			("execution", "0255_task_capacity_wait_kind"),
			("execution", "0256_subnode_journal"),
			("execution", "0274_execution_cell_keys"),
			("execution", "0275_merge_subnode_journal_and_cells"),
			("execution", "0284_workload_egress_credentials"),
			("execution", "0285_gateway_row_locks"),
			("execution", "0286_merge_collaboration_execution_heads"),
			("execution", "0287_subnode_journal_index_state"),
			("execution", "0288_subnode_journal_primary_key_state"),
			("execution", "0289_journal_and_egress_constraint_state"),
			("execution", "0290_remote_preview_read_locks"),
			("execution", "0291_journal_tenant_roots"),
			("execution", "0292_egress_service_version"),
			("execution", "0293_egress_attachment_deadline"),
			("execution", "0294_task_layer_captures"),
			("execution", "0295_task_layer_captures_state"),
			("execution", "0296_tenant_references"),
			("execution", "0297_task_layer_storage"),
			("execution", "0298_merge_topology_and_model_relations"),
			("execution", "0299_task_layer_preservation_blocked"),
			("execution", "0247_external_agent_exchange_tenant"),
			("execution", "0300_merge_topology_and_external_agent_tenant"),
			("execution", "0301_layer_capture_relation"),
			("execution", "0302_egress_credential_relations"),
			("execution", "0303_provider_usage"),
			("execution", "0304_provider_usage_state"),
			("execution", "0303_context_journals"),
			("execution", "0303_task_pod_base_update"),
			("execution", "0304_context_journals_state"),
			("execution", "0301_task_layer_state_machines"),
			("execution", "0302_task_layer_state_machines_state"),
			("execution", "0303_task_layer_copy_and_fold"),
			("execution", "0304_task_layer_copy_and_fold_state"),
			("execution", "0305_event_publication"),
			("execution", "0306_upload_transfer_leases"),
			("execution", "0307_placement_wait_indexes"),
			("execution", "0308_placement_wait_fence"),
			("execution", "0303_cache_diagnostics"),
			("execution", "0304_cache_retention"),
			("execution", "0309_merge_placement_and_cache"),
			("execution", "0310_ask_delivery"),
			("execution", "0310_merge_placement_and_journals"),
			("execution", "0310_merge_task_pod_base_update"),
			("execution", "0310_run_causes"),
			("execution", "0311_run_leases"),
			("execution", "0312_run_inbox_heads"),
			("execution", "0313_card_heads"),
			("execution", "0314_settle_requests"),
			("execution", "0315_trigger_locks"),
			("execution", "0316_card_effects"),
			("execution", "0317_run_interventions"),
			("execution", "0318_merge_runner_and_card_writer"),
			("execution", "0319_merge_interventions_and_runner"),
			("execution", "0320_merge_ask_delivery"),
			("execution", "0321_merge_context_journals"),
			("execution", "0322_merge_provider_usage"),
			("execution", "0323_task_settlements"),
			("execution", "0324_external_agent_profile_holds"),
			("execution", "0325_external_agent_profile_holds_state"),
			("execution", "0326_settle_wait_state"),
			("execution", "0327_conductor_request_ledgers"),
			("execution", "0328_blob_deletion_fencing"),
			("execution", "0329_checkpoint_trees"),
			("execution", "0330_checkpoint_trees_state"),
			("execution", "0331_activation_wake_schedule"),
			("execution", "0332_card_judge_requests"),
			("execution", "0333_drive_job_staging"),
			("execution", "0334_drive_job_staging_state"),
			("execution", "0335_journal_maintenance"),
			("execution", "0336_cancelled_failure_delivery_backoff"),
			("execution", "0337_pod_heartbeats"),
			("execution", "0338_staging_claims"),
			("execution", "0339_pinned_definition_locks"),
		])
		.await;
	let tenant = "area-sleep";
	fixture.tenant_root(tenant).await;
	let node = aidash_domain::nodes::NodeName::derived(tenant).to_string();
	let home = format!("aidash://migration/{node}");
	let scratch = fixture.scratch_space(tenant).await;
	let (thread, area) = (Uuid::new_v4(), Uuid::new_v4());
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let mut seed_tx = aidash_server::database::native::Pool::from(pool.clone())
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	aidash_server::database::lock_order::execute_fresh_row(
		&mut *seed_tx,
		aidash_server::database::lock_order::LockResource::Threads,
		aidash_server::database::lock_order::LockKey::Uuid(thread),
		None,
		|insert| {
			insert
				.columns(
					[
						"id",
						"tenant",
						"node",
						"title",
						"revision",
						"scratch_space_id",
						"created_by",
					]
					.map(Alias::new),
				)
				.values_panic::<_, reinhardt::query::Value>([
					thread.into(),
					tenant.into(),
					node.clone().into(),
					"Area queue".into(),
					0_i64.into(),
					scratch.into(),
					"alice".into(),
				]);
		},
	)
	.await
	.unwrap();
	seed_tx.commit().await.unwrap();
	sqlx::query("INSERT INTO core_areas (id, tenant, home_node, agent_id, owner, thread_id, state) VALUES ($1, $2, $3, 'agent', 'alice', $4, 'active')")
		.bind(area).bind(tenant).bind(&home).bind(thread).execute(&pool).await.unwrap();
	let states = [
		("READY", "PAUSED", "", false),
		("WAITING", "ACTIVE", "task_wait", false),
		("READY", "ACTIVE", "", false),
		("WAITING", "ACTIVE", "failure_delivery", false),
		("WAITING", "ACTIVE", "task_wait", true),
		("COMPLETED", "PAUSED", "", false),
	];
	for ((phase, control, reason, leased), sequence) in states.into_iter().zip(1_i64..) {
		let run = Uuid::new_v4();
		let mut run_tx = aidash_server::database::native::Pool::from(pool.clone())
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
		aidash_server::database::lock_order::execute_fresh_row(
			&mut *run_tx,
			aidash_server::database::lock_order::LockResource::TaskExecutions,
			aidash_server::database::lock_order::LockKey::Uuid(run),
			None,
			|insert| {
				insert
					.columns([
						"id",
						"tenant",
						"task_id",
						"thread_id",
						"node",
						"home_node",
						"agent_id",
						"agent_version",
						"phase",
						"control",
						"pending",
						"lease_owner",
						"lease_until",
					])
					.from_subquery(
						Query::select()
							.expr(Expr::value(run))
							.expr(Expr::value(tenant))
							.expr(Expr::value(Uuid::new_v4()))
							.expr(Expr::value(thread))
							.expr(Expr::value(node.as_str()))
							.expr(Expr::value(home.as_str()))
							.expr(Expr::value("agent"))
							.expr(Expr::value("1"))
							.expr(Expr::value(phase))
							.expr(Expr::value(control))
							.expr(Expr::value(
								json!({"data": {"reason": reason}, "state_version": 1}),
							))
							.expr(Expr::value(leased.then(Uuid::new_v4)))
							.expr(Expr::value(
								leased.then(|| chrono::Utc::now() + chrono::Duration::minutes(5)),
							))
							.to_owned(),
					);
			},
		)
		.await
		.unwrap();
		run_tx.commit().await.unwrap();
		sqlx::query(
			"INSERT INTO core_runs (run_id, area_id, sequence, tenant) VALUES ($1, $2, $3, $4)",
		)
		.bind(run)
		.bind(area)
		.bind(sequence)
		.bind(tenant)
		.execute(&pool)
		.await
		.unwrap();
	}

	// Keep the old queue through this historical assertion and reversal.
	fixture
		.migrate_excluding(&[
			("execution", "0197_unorder_runs"),
			("execution", "0198_unordered_run_bindings"),
			("execution", "0199_unpin_live_previews"),
			("execution", "0200_detach_run_area_bindings"),
			("execution", "0201_retire_area_holds"),
			("execution", "0202_tus_uploads"),
			("execution", "0203_tus_upload_model_state"),
			("execution", "0204_drive_copy_contract"),
			("execution", "0205_capacity_limits"),
			("execution", "0206_capacity_limits_state"),
			("execution", "0207_dependency_outages"),
			("execution", "0208_dependency_outages_state"),
			("execution", "0220_drive_read_dependencies"),
			("execution", "0221_drive_read_dependencies_state"),
			("execution", "0225_task_execution_pods"),
			("execution", "0226_task_execution_pod_state"),
			("execution", "0235_task_layer_fold"),
			("execution", "0236_task_layer_fold_state"),
			("execution", "0237_completion_fold_leftovers"),
			("execution", "0238_completion_fold_leftovers_state"),
			("execution", "0209_reopen_judge"),
			("execution", "0210_conducted_members"),
			("execution", "0211_question_recipient"),
			("execution", "0212_conducted_members_state"),
			("execution", "0213_addressed_question_run_scope"),
			("execution", "0239_merge_topology_and_task_layers"),
			("execution", "0239_completion_attachment_limits"),
			("execution", "0240_generation_actual_usage"),
			("execution", "0241_generation_actual_usage_state"),
			("execution", "0242_external_agent_history"),
			("execution", "0243_external_agent_history_state"),
			("execution", "0244_external_agent_sign_in"),
			("execution", "0245_external_agent_sign_in_state"),
			("execution", "0246_model_relations"),
			("execution", "0246_merge_topology_and_actual_usage"),
			("execution", "0247_task_layer_sources"),
			("execution", "0248_task_layer_release"),
			("execution", "0249_task_capacity_waits"),
			("execution", "0250_invocation_unrecorded"),
			("execution", "0251_invocation_unrecorded_state"),
			("execution", "0252_task_layer_unsaved"),
			("execution", "0253_inference_attempt_throttle"),
			("execution", "0254_task_pod_reservation"),
			("execution", "0255_task_capacity_wait_kind"),
			("execution", "0256_subnode_journal"),
			("execution", "0274_execution_cell_keys"),
			("execution", "0275_merge_subnode_journal_and_cells"),
			("execution", "0284_workload_egress_credentials"),
			("execution", "0285_gateway_row_locks"),
			("execution", "0286_merge_collaboration_execution_heads"),
			("execution", "0287_subnode_journal_index_state"),
			("execution", "0288_subnode_journal_primary_key_state"),
			("execution", "0289_journal_and_egress_constraint_state"),
			("execution", "0290_remote_preview_read_locks"),
			("execution", "0291_journal_tenant_roots"),
			("execution", "0292_egress_service_version"),
			("execution", "0293_egress_attachment_deadline"),
			("execution", "0294_task_layer_captures"),
			("execution", "0295_task_layer_captures_state"),
			("execution", "0296_tenant_references"),
			("execution", "0297_task_layer_storage"),
			("execution", "0298_merge_topology_and_model_relations"),
			("execution", "0299_task_layer_preservation_blocked"),
			("execution", "0247_external_agent_exchange_tenant"),
			("execution", "0300_merge_topology_and_external_agent_tenant"),
			("execution", "0301_layer_capture_relation"),
			("execution", "0302_egress_credential_relations"),
			("execution", "0303_provider_usage"),
			("execution", "0304_provider_usage_state"),
			("execution", "0303_context_journals"),
			("execution", "0303_task_pod_base_update"),
			("execution", "0304_context_journals_state"),
			("execution", "0301_task_layer_state_machines"),
			("execution", "0302_task_layer_state_machines_state"),
			("execution", "0303_task_layer_copy_and_fold"),
			("execution", "0304_task_layer_copy_and_fold_state"),
			("execution", "0305_event_publication"),
			("execution", "0306_upload_transfer_leases"),
			("execution", "0307_placement_wait_indexes"),
			("execution", "0308_placement_wait_fence"),
			("execution", "0303_cache_diagnostics"),
			("execution", "0304_cache_retention"),
			("execution", "0309_merge_placement_and_cache"),
			("execution", "0310_ask_delivery"),
			("execution", "0310_merge_placement_and_journals"),
			("execution", "0310_merge_task_pod_base_update"),
			("execution", "0310_run_causes"),
			("execution", "0311_run_leases"),
			("execution", "0312_run_inbox_heads"),
			("execution", "0313_card_heads"),
			("execution", "0314_settle_requests"),
			("execution", "0315_trigger_locks"),
			("execution", "0316_card_effects"),
			("execution", "0317_run_interventions"),
			("execution", "0318_merge_runner_and_card_writer"),
			("execution", "0319_merge_interventions_and_runner"),
			("execution", "0320_merge_ask_delivery"),
			("execution", "0321_merge_context_journals"),
			("execution", "0322_merge_provider_usage"),
			("execution", "0323_task_settlements"),
			("execution", "0324_external_agent_profile_holds"),
			("execution", "0325_external_agent_profile_holds_state"),
			("execution", "0326_settle_wait_state"),
			("execution", "0327_conductor_request_ledgers"),
			("execution", "0328_blob_deletion_fencing"),
			("execution", "0329_checkpoint_trees"),
			("execution", "0330_checkpoint_trees_state"),
			("execution", "0331_activation_wake_schedule"),
			("execution", "0332_card_judge_requests"),
			("execution", "0333_drive_job_staging"),
			("execution", "0334_drive_job_staging_state"),
			("execution", "0335_journal_maintenance"),
			("execution", "0336_cancelled_failure_delivery_backoff"),
			("execution", "0337_pod_heartbeats"),
			("execution", "0338_staging_claims"),
			("execution", "0339_pinned_definition_locks"),
		])
		.await;
	let asleep: Vec<bool> =
		sqlx::query_scalar("SELECT asleep FROM core_runs WHERE area_id = $1 ORDER BY sequence")
			.bind(area)
			.fetch_all(&pool)
			.await
			.unwrap();
	assert_eq!(asleep, vec![true, true, false, false, false, false]);

	let migration = FilesystemSource::new(fixture.directory.path().join("migrations"))
		.get_migration("execution", "0153_area_queue_sleep")
		.await
		.unwrap();
	let mut executor = DatabaseMigrationExecutor::new(fixture.connection.clone());
	executor.rollback_migrations(&[migration]).await.unwrap();
	let remains: i64 = sqlx::query_scalar("SELECT count(*) FROM core_runs WHERE area_id = $1")
		.bind(area)
		.fetch_one(&pool)
		.await
		.unwrap();
	assert_eq!(remains, i64::try_from(states.len()).unwrap());
	let has_asleep: bool = sqlx::query_scalar(
		"SELECT EXISTS (SELECT 1 FROM information_schema.columns WHERE table_schema = 'public' AND table_name = 'core_runs' AND column_name = 'asleep')",
	)
	.fetch_one(&pool).await.unwrap();
	assert!(!has_asleep);
}

/// execution 0148 merges the Working Areas of one key into the most usable
/// one (#1008, ADR 0140): the active Area survives though the retained one
/// has the larger id, the merged Area's Run queues after the survivor's own,
/// and nothing names the merged Area afterwards.
#[rstest]
#[tokio::test]
async fn merged_working_areas_keep_the_active_one_and_leave_no_reference_behind(
	#[future] fresh_database: MigrationFixture,
) {
	// Arrange: the history just before 0148, a Thread and two Areas of one
	// key (they differed by reply thread), the retained one with the larger
	// id holding a Run and a message's file version.
	let fixture = fresh_database.await;
	fixture
		.migrate_before_goals(&[
			("execution", "0148_threads"),
			("execution", "0149_threads_state"),
			("execution", "0150_task_executions"),
			("execution", "0151_task_executions_state"),
			("execution", "0152_stint_leases"),
			("execution", "0153_area_queue_sleep"),
			("execution", "0154_worker_stints"),
			("execution", "0155_model_calls"),
			("execution", "0156_model_call_state"),
			("execution", "0157_stdio_session_recheck"),
			("execution", "0160_stdio_session_model_state"),
			("execution", "0161_generation_subnode_cleanup"),
			("execution", "0162_scope_host_debits"),
			("execution", "0163_scope_host_debit_state"),
			("execution", "0164_model_call_recovery"),
			("execution", "0165_background_time_limit"),
			("execution", "0166_scope_connection_debits"),
			("execution", "0167_activation_stream_position"),
			("execution", "0168_activation_stream_model_state"),
			("execution", "0169_auxiliary_dispatch_deployment"),
			("execution", "0170_setting_requests"),
			("execution", "0171_setting_requests_state"),
			("execution", "0172_artifact_file_retention"),
			("execution", "0185_handover_previews"),
			("execution", "0186_handover_previews_state"),
			("execution", "0187_plugin_data_file_count"),
			("execution", "0197_unorder_runs"),
			("execution", "0198_unordered_run_bindings"),
			("execution", "0199_unpin_live_previews"),
			("execution", "0200_detach_run_area_bindings"),
			("execution", "0201_retire_area_holds"),
			("execution", "0202_tus_uploads"),
			("execution", "0203_tus_upload_model_state"),
			("execution", "0204_drive_copy_contract"),
			("execution", "0205_capacity_limits"),
			("execution", "0206_capacity_limits_state"),
			("execution", "0207_dependency_outages"),
			("execution", "0208_dependency_outages_state"),
			("execution", "0220_drive_read_dependencies"),
			("execution", "0221_drive_read_dependencies_state"),
			("execution", "0225_task_execution_pods"),
			("execution", "0226_task_execution_pod_state"),
			("execution", "0235_task_layer_fold"),
			("execution", "0236_task_layer_fold_state"),
			("execution", "0237_completion_fold_leftovers"),
			("execution", "0238_completion_fold_leftovers_state"),
			("execution", "0209_reopen_judge"),
			("execution", "0210_conducted_members"),
			("execution", "0211_question_recipient"),
			("execution", "0212_conducted_members_state"),
			("execution", "0213_addressed_question_run_scope"),
			("execution", "0239_merge_topology_and_task_layers"),
			("execution", "0239_completion_attachment_limits"),
			("execution", "0240_generation_actual_usage"),
			("execution", "0241_generation_actual_usage_state"),
			("execution", "0242_external_agent_history"),
			("execution", "0243_external_agent_history_state"),
			("execution", "0244_external_agent_sign_in"),
			("execution", "0245_external_agent_sign_in_state"),
			("execution", "0246_model_relations"),
			("execution", "0246_merge_topology_and_actual_usage"),
			("execution", "0247_task_layer_sources"),
			("execution", "0248_task_layer_release"),
			("execution", "0249_task_capacity_waits"),
			("execution", "0250_invocation_unrecorded"),
			("execution", "0251_invocation_unrecorded_state"),
			("execution", "0252_task_layer_unsaved"),
			("execution", "0253_inference_attempt_throttle"),
			("execution", "0254_task_pod_reservation"),
			("execution", "0255_task_capacity_wait_kind"),
			("execution", "0256_subnode_journal"),
			("execution", "0274_execution_cell_keys"),
			("execution", "0275_merge_subnode_journal_and_cells"),
			("execution", "0284_workload_egress_credentials"),
			("execution", "0285_gateway_row_locks"),
			("execution", "0286_merge_collaboration_execution_heads"),
			("execution", "0287_subnode_journal_index_state"),
			("execution", "0288_subnode_journal_primary_key_state"),
			("execution", "0289_journal_and_egress_constraint_state"),
			("execution", "0290_remote_preview_read_locks"),
			("execution", "0291_journal_tenant_roots"),
			("execution", "0292_egress_service_version"),
			("execution", "0293_egress_attachment_deadline"),
			("execution", "0294_task_layer_captures"),
			("execution", "0295_task_layer_captures_state"),
			("execution", "0296_tenant_references"),
			("execution", "0297_task_layer_storage"),
			("execution", "0298_merge_topology_and_model_relations"),
			("execution", "0299_task_layer_preservation_blocked"),
			("execution", "0247_external_agent_exchange_tenant"),
			("execution", "0300_merge_topology_and_external_agent_tenant"),
			("execution", "0301_layer_capture_relation"),
			("execution", "0302_egress_credential_relations"),
			("execution", "0303_provider_usage"),
			("execution", "0304_provider_usage_state"),
			("execution", "0303_context_journals"),
			("execution", "0303_task_pod_base_update"),
			("execution", "0304_context_journals_state"),
			("execution", "0301_task_layer_state_machines"),
			("execution", "0302_task_layer_state_machines_state"),
			("execution", "0303_task_layer_copy_and_fold"),
			("execution", "0304_task_layer_copy_and_fold_state"),
			("execution", "0305_event_publication"),
			("execution", "0306_upload_transfer_leases"),
			("execution", "0307_placement_wait_indexes"),
			("execution", "0308_placement_wait_fence"),
			("execution", "0303_cache_diagnostics"),
			("execution", "0304_cache_retention"),
			("execution", "0309_merge_placement_and_cache"),
			("execution", "0310_ask_delivery"),
			("execution", "0310_merge_placement_and_journals"),
			("execution", "0310_merge_task_pod_base_update"),
			("execution", "0310_run_causes"),
			("execution", "0311_run_leases"),
			("execution", "0312_run_inbox_heads"),
			("execution", "0313_card_heads"),
			("execution", "0314_settle_requests"),
			("execution", "0315_trigger_locks"),
			("execution", "0316_card_effects"),
			("execution", "0317_run_interventions"),
			("execution", "0318_merge_runner_and_card_writer"),
			("execution", "0319_merge_interventions_and_runner"),
			("execution", "0320_merge_ask_delivery"),
			("execution", "0321_merge_context_journals"),
			("execution", "0322_merge_provider_usage"),
			("execution", "0323_task_settlements"),
			("execution", "0324_external_agent_profile_holds"),
			("execution", "0325_external_agent_profile_holds_state"),
			("execution", "0326_settle_wait_state"),
			("execution", "0327_conductor_request_ledgers"),
			("execution", "0328_blob_deletion_fencing"),
			("execution", "0329_checkpoint_trees"),
			("execution", "0330_checkpoint_trees_state"),
			("execution", "0331_activation_wake_schedule"),
			("execution", "0332_card_judge_requests"),
			("execution", "0333_drive_job_staging"),
			("execution", "0334_drive_job_staging_state"),
			("execution", "0335_journal_maintenance"),
			("execution", "0336_cancelled_failure_delivery_backoff"),
			("execution", "0337_pod_heartbeats"),
			("execution", "0338_staging_claims"),
			("execution", "0339_pinned_definition_locks"),
		])
		.await;
	fixture.tenant_root("area-merge").await;
	let node = aidash_domain::nodes::NodeName::derived("area-merge").to_string();
	let scratch_space_id = fixture.scratch_space("area-merge").await;
	let thread = Uuid::new_v4();
	let execute = async |sql: String| fixture.connection.execute(&sql, vec![]).await.unwrap();
	let mut thread_tx = aidash_server::database::native::Pool::from(
		fixture.connection.clone().into_postgres().unwrap(),
	)
	.begin(&aidash_application::tenancy::TEST_FIXTURE)
	.await
	.unwrap();
	aidash_server::database::lock_order::execute_fresh_row(
		&mut *thread_tx,
		aidash_server::database::lock_order::LockResource::Threads,
		aidash_server::database::lock_order::LockKey::Uuid(thread),
		None,
		|insert| {
			insert
				.columns(
					[
						"id",
						"tenant",
						"node",
						"title",
						"revision",
						"scratch_space_id",
						"created_by",
					]
					.map(Alias::new),
				)
				.values_panic::<_, reinhardt::query::Value>([
					thread.into(),
					"area-merge".into(),
					node.clone().into(),
					"Merge".into(),
					0_i64.into(),
					scratch_space_id.into(),
					"alice".into(),
				]);
		},
	)
	.await
	.unwrap();
	thread_tx.commit().await.unwrap();
	let (active, retained) = (Uuid::from_u128(1), Uuid::from_u128(u128::MAX));
	for (area, state, next_sequence) in [(active, "active", 3_i64), (retained, "retained", 2)] {
		execute(
			Query::insert()
				.into_table(Alias::new("core_areas"))
				.columns(
					[
						"id",
						"tenant",
						"home_node",
						"agent_id",
						"owner",
						"workspace_id",
						"thread_id",
						"state",
						"next_sequence",
					]
					.map(Alias::new),
				)
				.values_panic::<_, reinhardt::query::Value>([
					area.into(),
					"area-merge".into(),
					format!("aidash://migration/{node}").into(),
					"agent".into(),
					"alice".into(),
					thread.into(),
					Uuid::new_v4().into(),
					state.into(),
					next_sequence.into(),
				])
				.to_string(PostgresQueryBuilder),
		)
		.await;
	}
	let message = Uuid::new_v4();
	execute(
		Query::insert()
			.into_table(Alias::new("messages"))
			// Keyed: the message gate's keyless branch still names
			// `workspace_id` until 0148 re-creates it.
			.columns(
				[
					"id",
					"tenant",
					"thread_id",
					"sender",
					"content",
					"idempotency_key",
				]
				.map(Alias::new),
			)
			.values_panic::<_, reinhardt::query::Value>([
				message.into(),
				"area-merge".into(),
				thread.into(),
				"alice".into(),
				"See the file".into(),
				"fixture:area-merge".into(),
			])
			.to_string(PostgresQueryBuilder),
	)
	.await;
	execute(
		Query::insert()
			.into_table(Alias::new("message_file_versions"))
			.columns(
				[
					"id",
					"message_id",
					"file_id",
					"tenant",
					"area_id",
					"revision",
					"path",
					"digest",
					"size",
					"media_type",
					"created_at",
				]
				.map(Alias::new),
			)
			.values_panic::<_, reinhardt::query::Value>([
				Uuid::new_v4().into(),
				message.into(),
				Uuid::new_v4().into(),
				"area-merge".into(),
				retained.into(),
				1_i64.into(),
				"notes.txt".into(),
				"sha256:00".into(),
				0_i64.into(),
				"text/plain".into(),
				chrono::Utc::now().into(),
			])
			.to_string(PostgresQueryBuilder),
	)
	.await;
	let (own, merged) = (Uuid::new_v4(), Uuid::new_v4());
	for (run, area, sequence) in [(own, active, 2_i64), (merged, retained, 1)] {
		execute(
			Query::insert()
				.into_table(Alias::new("runs"))
				.columns(
					[
						"id",
						"tenant",
						"task_id",
						"workspace_id",
						"node",
						"home_node",
						"agent_id",
						"agent_version",
						"phase",
					]
					.map(Alias::new),
				)
				.values_panic::<_, reinhardt::query::Value>([
					run.into(),
					"area-merge".into(),
					Uuid::new_v4().into(),
					thread.into(),
					node.clone().into(),
					format!("aidash://migration/{node}").into(),
					"agent".into(),
					"1".into(),
					"COMPLETED".into(),
				])
				.to_string(PostgresQueryBuilder),
		)
		.await;
		execute(
			Query::insert()
				.into_table(Alias::new("core_runs"))
				.columns(["run_id", "area_id", "sequence", "tenant"].map(Alias::new))
				.values_panic::<_, reinhardt::query::Value>([
					run.into(),
					area.into(),
					sequence.into(),
					"area-merge".into(),
				])
				.to_string(PostgresQueryBuilder),
		)
		.await;
	}

	// Act
	fixture
		.migrate_excluding(&[
			("execution", "0197_unorder_runs"),
			("execution", "0198_unordered_run_bindings"),
			("execution", "0199_unpin_live_previews"),
			("execution", "0200_detach_run_area_bindings"),
			("execution", "0201_retire_area_holds"),
			("execution", "0202_tus_uploads"),
			("execution", "0203_tus_upload_model_state"),
			("execution", "0204_drive_copy_contract"),
			("execution", "0205_capacity_limits"),
			("execution", "0206_capacity_limits_state"),
			("execution", "0207_dependency_outages"),
			("execution", "0208_dependency_outages_state"),
			("execution", "0220_drive_read_dependencies"),
			("execution", "0221_drive_read_dependencies_state"),
			("execution", "0225_task_execution_pods"),
			("execution", "0226_task_execution_pod_state"),
			("execution", "0235_task_layer_fold"),
			("execution", "0236_task_layer_fold_state"),
			("execution", "0237_completion_fold_leftovers"),
			("execution", "0238_completion_fold_leftovers_state"),
			("execution", "0209_reopen_judge"),
			("execution", "0210_conducted_members"),
			("execution", "0211_question_recipient"),
			("execution", "0212_conducted_members_state"),
			("execution", "0213_addressed_question_run_scope"),
			("execution", "0239_merge_topology_and_task_layers"),
			("execution", "0239_completion_attachment_limits"),
			("execution", "0240_generation_actual_usage"),
			("execution", "0241_generation_actual_usage_state"),
			("execution", "0242_external_agent_history"),
			("execution", "0243_external_agent_history_state"),
			("execution", "0244_external_agent_sign_in"),
			("execution", "0245_external_agent_sign_in_state"),
			("execution", "0246_model_relations"),
			("execution", "0246_merge_topology_and_actual_usage"),
			("execution", "0247_task_layer_sources"),
			("execution", "0248_task_layer_release"),
			("execution", "0249_task_capacity_waits"),
			("execution", "0250_invocation_unrecorded"),
			("execution", "0251_invocation_unrecorded_state"),
			("execution", "0252_task_layer_unsaved"),
			("execution", "0253_inference_attempt_throttle"),
			("execution", "0254_task_pod_reservation"),
			("execution", "0255_task_capacity_wait_kind"),
			("execution", "0256_subnode_journal"),
			("execution", "0274_execution_cell_keys"),
			("execution", "0275_merge_subnode_journal_and_cells"),
			("execution", "0284_workload_egress_credentials"),
			("execution", "0285_gateway_row_locks"),
			("execution", "0286_merge_collaboration_execution_heads"),
			("execution", "0287_subnode_journal_index_state"),
			("execution", "0288_subnode_journal_primary_key_state"),
			("execution", "0289_journal_and_egress_constraint_state"),
			("execution", "0290_remote_preview_read_locks"),
			("execution", "0291_journal_tenant_roots"),
			("execution", "0292_egress_service_version"),
			("execution", "0293_egress_attachment_deadline"),
			("execution", "0294_task_layer_captures"),
			("execution", "0295_task_layer_captures_state"),
			("execution", "0296_tenant_references"),
			("execution", "0297_task_layer_storage"),
			("execution", "0298_merge_topology_and_model_relations"),
			("execution", "0299_task_layer_preservation_blocked"),
			("execution", "0247_external_agent_exchange_tenant"),
			("execution", "0300_merge_topology_and_external_agent_tenant"),
			("execution", "0301_layer_capture_relation"),
			("execution", "0302_egress_credential_relations"),
			("execution", "0303_provider_usage"),
			("execution", "0304_provider_usage_state"),
			("execution", "0303_context_journals"),
			("execution", "0303_task_pod_base_update"),
			("execution", "0304_context_journals_state"),
			("execution", "0301_task_layer_state_machines"),
			("execution", "0302_task_layer_state_machines_state"),
			("execution", "0303_task_layer_copy_and_fold"),
			("execution", "0304_task_layer_copy_and_fold_state"),
			("execution", "0305_event_publication"),
			("execution", "0306_upload_transfer_leases"),
			("execution", "0307_placement_wait_indexes"),
			("execution", "0308_placement_wait_fence"),
			("execution", "0303_cache_diagnostics"),
			("execution", "0304_cache_retention"),
			("execution", "0309_merge_placement_and_cache"),
			("execution", "0310_ask_delivery"),
			("execution", "0310_merge_placement_and_journals"),
			("execution", "0310_merge_task_pod_base_update"),
			("execution", "0310_run_causes"),
			("execution", "0311_run_leases"),
			("execution", "0312_run_inbox_heads"),
			("execution", "0313_card_heads"),
			("execution", "0314_settle_requests"),
			("execution", "0315_trigger_locks"),
			("execution", "0316_card_effects"),
			("execution", "0317_run_interventions"),
			("execution", "0318_merge_runner_and_card_writer"),
			("execution", "0319_merge_interventions_and_runner"),
			("execution", "0320_merge_ask_delivery"),
			("execution", "0321_merge_context_journals"),
			("execution", "0322_merge_provider_usage"),
			("execution", "0323_task_settlements"),
			("execution", "0324_external_agent_profile_holds"),
			("execution", "0325_external_agent_profile_holds_state"),
			("execution", "0326_settle_wait_state"),
			("execution", "0327_conductor_request_ledgers"),
			("execution", "0328_blob_deletion_fencing"),
			("execution", "0329_checkpoint_trees"),
			("execution", "0330_checkpoint_trees_state"),
			("execution", "0331_activation_wake_schedule"),
			("execution", "0332_card_judge_requests"),
			("execution", "0333_drive_job_staging"),
			("execution", "0334_drive_job_staging_state"),
			("execution", "0335_journal_maintenance"),
			("execution", "0336_cancelled_failure_delivery_backoff"),
			("execution", "0337_pod_heartbeats"),
			("execution", "0338_staging_claims"),
			("execution", "0339_pinned_definition_locks"),
		])
		.await;

	// Assert: the active Area is the key's only one.
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let areas: Vec<(Uuid, String, i64)> =
		sqlx::query_as("SELECT id, state, next_sequence FROM core_areas WHERE thread_id = $1")
			.bind(thread)
			.fetch_all(&pool)
			.await
			.unwrap();
	assert_eq!(areas, vec![(active, "active".to_owned(), 4)]);
	// The merged Run names it and queues after the survivor's own Run.
	let runs: Vec<(Uuid, Uuid, i64)> =
		sqlx::query_as("SELECT run_id, area_id, sequence FROM core_runs ORDER BY sequence")
			.fetch_all(&pool)
			.await
			.unwrap();
	assert_eq!(runs, vec![(own, active, 2), (merged, active, 3)]);
	let cited: Uuid = sqlx::query_scalar("SELECT area_id FROM message_file_versions")
		.fetch_one(&pool)
		.await
		.unwrap();
	assert_eq!(cited, active);
	// No row names an Area that is gone.
	for table in [
		"core_runs",
		"core_operations",
		"core_objects",
		"core_records",
		"core_previews",
		"message_file_versions",
		"semantic_image_publications",
	] {
		let dangling: i64 = sqlx::query_scalar(&format!(
			"SELECT count(*) FROM {table} t WHERE t.area_id IS NOT NULL AND NOT EXISTS (SELECT 1 FROM core_areas a WHERE a.id = t.area_id)"
		))
		.fetch_one(&pool)
		.await
		.unwrap();
		assert_eq!(dangling, 0, "{table}");
	}
	// Every other table that names an Area has a key to it, so its rows go
	// with the merged Area.
	let unkeyed: Vec<String> = sqlx::query_scalar(
		"SELECT c.table_name::text FROM information_schema.columns c WHERE c.table_schema = 'public' AND c.column_name = 'area_id' AND c.table_name::text NOT IN ('core_runs', 'core_operations', 'core_objects', 'core_records', 'core_previews', 'message_file_versions', 'semantic_image_publications') AND NOT EXISTS (SELECT 1 FROM information_schema.key_column_usage k JOIN information_schema.referential_constraints r ON r.constraint_name = k.constraint_name AND r.constraint_schema = k.constraint_schema WHERE k.table_schema = 'public' AND k.table_name = c.table_name AND k.column_name = 'area_id') ORDER BY 1",
	)
	.fetch_all(&pool)
	.await
	.unwrap();
	assert!(unkeyed.is_empty(), "{unkeyed:?}");
}

#[rstest]
#[tokio::test]
async fn thread_member_policy_names_thread_actions_kind_and_attribute(
	#[future] fresh_database: MigrationFixture,
) {
	// Arrange: a stored bundle from before #1008, with a custom condition.
	let fixture = fresh_database.await;
	fixture
		.migrate_before_goals(&[
			("identity", "0111_thread_member_policy"),
			("identity", "0112_budget_lineage"),
			("identity", "0113_budget_notice_delivery"),
			("identity", "0114_policy_revision_backfill"),
			("identity", "0115_suspension_resume_refusal"),
			("identity", "0118_mcp_client_sign_in"),
			("identity", "0119_model_approval_scope"),
			("identity", "0120_oauth_client_provider"),
			("identity", "0124_site_signins"),
			("identity", "0125_site_signins_rls"),
			("identity", "0126_site_signins_state"),
			("execution", "0150_task_executions"),
			("execution", "0151_task_executions_state"),
			("execution", "0152_stint_leases"),
			("execution", "0153_area_queue_sleep"),
			("execution", "0154_worker_stints"),
			("execution", "0155_model_calls"),
			("execution", "0156_model_call_state"),
			("execution", "0157_stdio_session_recheck"),
			("execution", "0160_stdio_session_model_state"),
			("execution", "0161_generation_subnode_cleanup"),
			("execution", "0162_scope_host_debits"),
			("execution", "0163_scope_host_debit_state"),
			("execution", "0164_model_call_recovery"),
			("execution", "0165_background_time_limit"),
			("execution", "0166_scope_connection_debits"),
			("execution", "0167_activation_stream_position"),
			("execution", "0168_activation_stream_model_state"),
			("execution", "0169_auxiliary_dispatch_deployment"),
			("execution", "0170_setting_requests"),
			("execution", "0171_setting_requests_state"),
			("execution", "0172_artifact_file_retention"),
			("execution", "0185_handover_previews"),
			("execution", "0186_handover_previews_state"),
			("execution", "0187_plugin_data_file_count"),
			("execution", "0197_unorder_runs"),
			("execution", "0198_unordered_run_bindings"),
			("execution", "0199_unpin_live_previews"),
			("execution", "0200_detach_run_area_bindings"),
			("execution", "0201_retire_area_holds"),
			("execution", "0202_tus_uploads"),
			("execution", "0203_tus_upload_model_state"),
			("execution", "0204_drive_copy_contract"),
			("execution", "0205_capacity_limits"),
			("execution", "0206_capacity_limits_state"),
			("execution", "0207_dependency_outages"),
			("execution", "0208_dependency_outages_state"),
			("execution", "0220_drive_read_dependencies"),
			("execution", "0221_drive_read_dependencies_state"),
			("execution", "0225_task_execution_pods"),
			("execution", "0226_task_execution_pod_state"),
			("execution", "0235_task_layer_fold"),
			("execution", "0236_task_layer_fold_state"),
			("execution", "0237_completion_fold_leftovers"),
			("execution", "0238_completion_fold_leftovers_state"),
			("execution", "0209_reopen_judge"),
			("execution", "0210_conducted_members"),
			("execution", "0211_question_recipient"),
			("execution", "0212_conducted_members_state"),
			("execution", "0213_addressed_question_run_scope"),
			("execution", "0239_merge_topology_and_task_layers"),
			("execution", "0239_completion_attachment_limits"),
			("execution", "0240_generation_actual_usage"),
			("execution", "0241_generation_actual_usage_state"),
			("execution", "0242_external_agent_history"),
			("execution", "0243_external_agent_history_state"),
			("execution", "0244_external_agent_sign_in"),
			("execution", "0245_external_agent_sign_in_state"),
			("execution", "0246_model_relations"),
			("execution", "0246_merge_topology_and_actual_usage"),
			("execution", "0247_task_layer_sources"),
			("execution", "0248_task_layer_release"),
			("execution", "0249_task_capacity_waits"),
			("execution", "0250_invocation_unrecorded"),
			("execution", "0251_invocation_unrecorded_state"),
			("execution", "0252_task_layer_unsaved"),
			("execution", "0253_inference_attempt_throttle"),
			("execution", "0254_task_pod_reservation"),
			("execution", "0255_task_capacity_wait_kind"),
			("execution", "0256_subnode_journal"),
			("execution", "0274_execution_cell_keys"),
			("execution", "0275_merge_subnode_journal_and_cells"),
			("execution", "0284_workload_egress_credentials"),
			("execution", "0285_gateway_row_locks"),
			("execution", "0286_merge_collaboration_execution_heads"),
			("execution", "0287_subnode_journal_index_state"),
			("execution", "0288_subnode_journal_primary_key_state"),
			("execution", "0289_journal_and_egress_constraint_state"),
			("execution", "0290_remote_preview_read_locks"),
			("execution", "0291_journal_tenant_roots"),
			("execution", "0292_egress_service_version"),
			("execution", "0293_egress_attachment_deadline"),
			("execution", "0294_task_layer_captures"),
			("execution", "0295_task_layer_captures_state"),
			("execution", "0296_tenant_references"),
			("execution", "0297_task_layer_storage"),
			("execution", "0298_merge_topology_and_model_relations"),
			("execution", "0299_task_layer_preservation_blocked"),
			("execution", "0247_external_agent_exchange_tenant"),
			("execution", "0300_merge_topology_and_external_agent_tenant"),
			("execution", "0301_layer_capture_relation"),
			("execution", "0302_egress_credential_relations"),
			("execution", "0303_provider_usage"),
			("execution", "0304_provider_usage_state"),
			("execution", "0303_context_journals"),
			("execution", "0303_task_pod_base_update"),
			("execution", "0304_context_journals_state"),
			("execution", "0301_task_layer_state_machines"),
			("execution", "0302_task_layer_state_machines_state"),
			("execution", "0303_task_layer_copy_and_fold"),
			("execution", "0304_task_layer_copy_and_fold_state"),
			("execution", "0305_event_publication"),
			("execution", "0306_upload_transfer_leases"),
			("execution", "0307_placement_wait_indexes"),
			("execution", "0308_placement_wait_fence"),
			("execution", "0303_cache_diagnostics"),
			("execution", "0304_cache_retention"),
			("execution", "0309_merge_placement_and_cache"),
			("execution", "0310_ask_delivery"),
			("execution", "0310_merge_placement_and_journals"),
			("execution", "0310_merge_task_pod_base_update"),
			("execution", "0310_run_causes"),
			("execution", "0311_run_leases"),
			("execution", "0312_run_inbox_heads"),
			("execution", "0313_card_heads"),
			("execution", "0314_settle_requests"),
			("execution", "0315_trigger_locks"),
			("execution", "0316_card_effects"),
			("execution", "0317_run_interventions"),
			("execution", "0318_merge_runner_and_card_writer"),
			("execution", "0319_merge_interventions_and_runner"),
			("execution", "0320_merge_ask_delivery"),
			("execution", "0321_merge_context_journals"),
			("execution", "0322_merge_provider_usage"),
			("execution", "0323_task_settlements"),
			("execution", "0324_external_agent_profile_holds"),
			("execution", "0325_external_agent_profile_holds_state"),
			("execution", "0326_settle_wait_state"),
			("execution", "0327_conductor_request_ledgers"),
			("execution", "0328_blob_deletion_fencing"),
			("execution", "0329_checkpoint_trees"),
			("execution", "0330_checkpoint_trees_state"),
			("execution", "0331_activation_wake_schedule"),
			("execution", "0332_card_judge_requests"),
			("execution", "0333_drive_job_staging"),
			("execution", "0334_drive_job_staging_state"),
			("execution", "0335_journal_maintenance"),
			("execution", "0336_cancelled_failure_delivery_backoff"),
			("execution", "0337_pod_heartbeats"),
			("execution", "0338_staging_claims"),
			("execution", "0339_pinned_definition_locks"),
		])
		.await;
	fixture.tenant_root("thread-policy").await;
	let before = json!({
		"tenant": "thread-policy",
		"subjects": {"alice": {"kind": "user"}},
		"policies": [{
			"id": "members",
			"effect": "allow",
			"subjects": {"any": true},
			"actions": [
				"workspace.create", "workspace.events", "workspace.read",
				"workspace.share", "workspace.update", "message.read"
			],
			"resources": {"kinds": ["workspace", "message"]},
			"condition": {
				"op": "exists",
				"value": {"source": "resource", "path": "/workspace_id"}
			}
		}]
	});
	let insert = Query::insert()
		.into_table(Alias::new("authorization_bundles"))
		.columns(["tenant", "revision", "document"].map(Alias::new))
		.values_panic::<_, reinhardt::query::Value>([
			"thread-policy".into(),
			1_i64.into(),
			before.into(),
		])
		.to_string(PostgresQueryBuilder);
	fixture.connection.execute(&insert, vec![]).await.unwrap();

	// Act
	fixture.migrate().await;

	// Assert: every Workspace name became the Thread's, the rest stayed, and
	// the bundle has a new revision.
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let (document, revision): (serde_json::Value, i64) = sqlx::query_as(
		"SELECT document, revision FROM authorization_bundles WHERE tenant = 'thread-policy'",
	)
	.fetch_one(&pool)
	.await
	.unwrap();
	assert_eq!(revision, 2);
	let policy = &document["policies"][0];
	assert_eq!(
		policy["actions"],
		json!([
			"thread.create",
			"thread.events",
			"thread.read",
			"thread.share",
			"thread.update",
			"message.read"
		])
	);
	assert_eq!(policy["resources"]["kinds"], json!(["thread", "message"]));
	assert_eq!(policy["condition"]["value"]["path"], "/thread_id");
	assert!(!document.to_string().contains("workspace"), "{document}");
}

/// The default member policy exactly as the database stored it before
/// `identity/0067_scratch_member_policy` (written out from 9a387f8372, not
/// derived from today's default) gains every later default grant on the way to
/// the head: 0067 and 0080 must keep matching it, and 0098 must match it after
/// renaming `schedule.create` in place (#1009 review).
#[rstest]
#[tokio::test]
async fn default_member_policy_upgrade_preserves_authorization_history(
	#[future] fresh_database: MigrationFixture,
) {
	// Arrange: the history without 0067 and everything that follows it, and a
	// Tenant with that policy. `migrate identity 0066_...` alone would apply
	// only its declared dependencies, and some identity migrations before it
	// read tables of other apps they do not name.
	let fixture = fresh_database.await;
	let migrations =
		FilesystemSource::new(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"))
			.all_migrations()
			.await
			.unwrap();
	let mut later = BTreeSet::from([(
		"identity".to_owned(),
		"0067_scratch_member_policy".to_owned(),
	)]);
	loop {
		let known = later.len();
		for migration in &migrations {
			if migration
				.dependencies
				.iter()
				.any(|dependency| later.contains(dependency))
			{
				later.insert((migration.app_label.clone(), migration.name.clone()));
			}
		}
		if later.len() == known {
			break;
		}
	}
	let excluded = later
		.iter()
		.map(|(app, name)| (app.as_str(), name.as_str()))
		.collect::<Vec<_>>();
	fixture.migrate_excluding(&excluded).await;
	let tenant = "member-policy-before-0067";
	let members = json!({
		"id": "members",
		"effect": "allow",
		"subjects": {"any": false, "groups": ["members"], "ids": [], "kinds": [], "roles": []},
		"actions": [
				"agent.configure", "agent.execute", "agent_dependency.read", "agent_draft.archive",
				"agent_draft.create", "agent_draft.read", "agent_draft.register", "agent_draft.share",
				"agent_draft.test", "agent_draft.transfer", "agent_draft.write", "agent_version.inspect",
				"approval.advance", "approval.mode.auto", "artifact.create", "artifact.read",
				"capability.request", "chatgpt.tokens.use.direct", "cluster.execute",
				"conversation.create", "conversation.read", "credential.create", "decision.evidence.read",
				"decision.invoke", "decision.state.read", "embedding.invoke", "file.delete", "file.read",
				"file.receive", "file.restore", "file.share", "file.transfer", "file.write",
				"generation.read", "generation.request", "generation.stop", "human.answer", "human.read",
				"human.request", "installation.create", "installation.read", "marketplace.browse",
				"marketplace.install", "marketplace.read", "memory.candidate.propose",
				"memory.candidate.read", "memory.derive", "memory.history.read", "memory.invoke",
				"memory.participant.create", "memory.participant.use", "memory.pin", "memory.read",
				"memory.reflect", "memory.use", "memory.write", "message.create", "message.read",
				"model.infer", "node.read", "node.use", "registry.create", "registry.read", "run.control",
				"run.message", "run.read", "semantic.index.manage", "semantic.read", "semantic.search",
				"semantic.use", "semantic.write", "skill.import", "skill.use", "task.abandon",
				"task.claim", "task.complete", "task.create", "task.delegate", "task.execute", "task.read",
				"thread.delete", "tool.invoke", "workspace.create", "workspace.events", "workspace.read",
				"workspace.share", "workspace.update"
		],
		"resources": {"ids": [], "kinds": ["*"]},
		"condition": null
	});
	let document = json!({
		"tenant": tenant,
		"groups": {"members": {}},
		"subjects": {"alice": {"kind": "user", "groups": ["members"]}},
		"policies": [members]
	});
	for sql in [
		Query::insert()
			.into_table(Alias::new("tenants"))
			.columns(["name", "personal", "created_at", "created_by_kind"].map(Alias::new))
			.from_subquery(
				Query::select()
					.expr(Expr::value(tenant))
					.expr(Expr::value(false))
					.expr(Expr::cust("clock_timestamp()"))
					.expr(Expr::value("deployment_administrator"))
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
		Query::insert()
			.into_table(Alias::new("authorization_bundles"))
			.columns(["tenant", "revision", "document"].map(Alias::new))
			.values_panic::<_, reinhardt::query::Value>([
				tenant.into(),
				1_i64.into(),
				document.clone().into(),
			])
			.to_string(PostgresQueryBuilder),
	] {
		fixture.connection.execute(&sql, vec![]).await.unwrap();
	}

	let pool = fixture.connection.clone().into_postgres().unwrap();
	sqlx::query(
		"INSERT INTO authorization_revisions (tenant, revision, document, actor) VALUES ($1, 1, $2, 'fixture')",
	)
	.bind(tenant)
	.bind(&document)
	.execute(&pool)
	.await
	.unwrap();

	// Act
	fixture
		.migrate_before_goals(&[
			("identity", "0114_policy_revision_backfill"),
			("identity", "0115_suspension_resume_refusal"),
			("identity", "0118_mcp_client_sign_in"),
			("identity", "0119_model_approval_scope"),
			("identity", "0120_oauth_client_provider"),
			("identity", "0124_site_signins"),
			("identity", "0125_site_signins_rls"),
			("identity", "0126_site_signins_state"),
		])
		.await;

	let authorization = aidash_server::apps::identity::services::Authorization {
		pool: pool.clone().into(),
	};
	let evaluation = |tenant: &str| {
		serde_json::from_value(json!({
			"subject": "alice",
			"action": "registry.create",
			"resource": {"tenant": tenant, "kind": "registry", "id": "fixture"}
		}))
		.unwrap()
	};
	// Load the historical policy before the runtime's row-lock function exists.
	let (revision, installed): (i64, serde_json::Value) =
		sqlx::query_as("SELECT revision, document FROM authorization_bundles WHERE tenant = $1")
			.bind(tenant)
			.fetch_one(&pool)
			.await
			.unwrap();
	let installed: aidash_domain::policy::PolicyBundle = serde_json::from_value(installed).unwrap();
	assert!(installed.evaluate(&evaluation(tenant)).allowed);
	assert_eq!(revision, 6);
	let revisions: Vec<(i64, serde_json::Value)> = sqlx::query_as(
		"SELECT revision, document FROM authorization_revisions WHERE tenant = $1 ORDER BY revision",
	)
	.bind(tenant)
	.fetch_all(&pool)
	.await
	.unwrap();
	assert_eq!(
		revisions
			.iter()
			.map(|(revision, _)| *revision)
			.collect::<Vec<_>>(),
		[1, 2, 3, 4, 5, 6]
	);
	let mut expected_actions = document["policies"][0]["actions"]
		.as_array()
		.unwrap()
		.iter()
		.map(|action| action.as_str().unwrap())
		.collect::<BTreeSet<_>>();
	let changes: [(&[&str], &[&str]); 6] = [
		(&[], &[]),
		(&[], &["scratch.create"]),
		(&[], &["schedule.create"]),
		(&["schedule.create"], &["duty.create"]),
		(&[], &["subnode.create"]),
		(
			&[
				"workspace.create",
				"workspace.events",
				"workspace.read",
				"workspace.share",
				"workspace.update",
			],
			&[
				"thread.create",
				"thread.events",
				"thread.read",
				"thread.share",
				"thread.update",
			],
		),
	];
	for ((revision, snapshot), (removed, added)) in revisions.iter().zip(changes) {
		for action in removed {
			expected_actions.remove(action);
		}
		expected_actions.extend(added.iter().copied());
		let stored_actions = snapshot["policies"][0]["actions"]
			.as_array()
			.unwrap()
			.iter()
			.map(|action| action.as_str().unwrap())
			.collect::<BTreeSet<_>>();
		assert_eq!(stored_actions, expected_actions, "revision {revision}");
	}

	// Assert: Scratch Spaces (0067), Duties (0080, renamed by 0098), Subnodes
	// (0098) and the Thread actions (0111) are granted, and no old name is left.
	let document: serde_json::Value =
		sqlx::query_scalar("SELECT document FROM authorization_bundles WHERE tenant = $1")
			.bind(tenant)
			.fetch_one(&pool)
			.await
			.unwrap();
	let actions = document["policies"][0]["actions"]
		.as_array()
		.unwrap()
		.iter()
		.map(|action| action.as_str().unwrap())
		.collect::<BTreeSet<_>>();
	for granted in [
		"scratch.create",
		"duty.create",
		"subnode.create",
		"thread.create",
		"thread.events",
		"thread.read",
		"thread.share",
		"thread.update",
	] {
		assert!(actions.contains(granted), "{granted}: {document}");
	}
	for former in ["schedule.create", "workspace.create", "workspace.read"] {
		assert!(!actions.contains(former), "{former}: {document}");
	}
	// A Tenant upgraded by the original migrations has a live document but
	// no matching history row. Give it a gap whose old document is unknown.
	let legacy_tenant = "member-policy-legacy-upgrade";
	fixture.tenant_root(legacy_tenant).await;
	let mut legacy_document = document;
	legacy_document["tenant"] = json!(legacy_tenant);
	sqlx::query(
		"INSERT INTO authorization_bundles (tenant, revision, document) VALUES ($1, 6, $2)",
	)
	.bind(legacy_tenant)
	.bind(&legacy_document)
	.execute(&pool)
	.await
	.unwrap();

	// Exercise the backfill's search path independently of the migration ledger.
	let mut tx = pool.begin().await.unwrap();
	sqlx::query("SET LOCAL search_path = pg_catalog")
		.execute(&mut *tx)
		.await
		.unwrap();
	let result = sqlx::raw_sql(include_str!(
		"../../../../migrations/identity/sql/forward/0114_policy_revision_backfill.sql"
	))
	.execute(&mut *tx)
	.await
	.unwrap();
	assert_eq!(result.rows_affected(), 1);
	tx.rollback().await.unwrap();

	fixture.migrate().await;

	let decision = authorization
		.evaluate(legacy_tenant, &evaluation(legacy_tenant))
		.await
		.unwrap();
	assert!(decision.allowed);
	assert_eq!(decision.revision, 6);
	let repaired: Vec<(i64, serde_json::Value)> = sqlx::query_as(
		"SELECT revision, document FROM authorization_revisions WHERE tenant = $1 ORDER BY revision",
	)
	.bind(legacy_tenant)
	.fetch_all(&pool)
	.await
	.unwrap();
	assert_eq!(repaired, [(6, legacy_document)]);
	pool.close().await;
}

/// `registry/0082_thread_source_scope`: the native memory Source validator
/// admits the scope `thread` (#1008) beside `participant` and the stored
/// `workspace`, and its reverse restores the 0067 body without it.
#[rstest]
#[tokio::test]
async fn thread_source_scope_migration_admits_thread_and_reverses(
	#[future] fresh_database: MigrationFixture,
) {
	// Arrange
	let fixture = fresh_database.await;
	fixture
		.migrate_excluding(&[("registry", "0097_remove_plugin_and_completion_limits")])
		.await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let accepts = async |scope: &str| {
		contract_accepts(
			&pool,
			"aidash_native_context_is_valid",
			vec![
				json!({"scope":scope,"memory":{"id":"native","version":"1.0.0"},"max_tokens":4096}),
				json!("source"),
			],
		)
		.await
	};
	for scope in ["participant", "thread", "workspace"] {
		assert!(accepts(scope).await, "{scope}");
	}
	assert!(!accepts("tenant").await);
	let migration =
		FilesystemSource::new(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"))
			.get_migration("registry", "0082_thread_source_scope")
			.await
			.unwrap();
	let mut executor = DatabaseMigrationExecutor::new(fixture.connection.clone());

	// Act and Assert: the reverse narrows the scope again, and reapplying widens it.
	executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap();
	assert!(!accepts("thread").await);
	assert!(accepts("workspace").await);
	executor.apply_migrations(&[migration]).await.unwrap();
	assert!(accepts("thread").await);
	pool.close().await;
}

#[rstest]
#[tokio::test]
async fn drive_tool_contract_admits_seeded_descriptors_and_independent_default_removals(
	#[future] fresh_database: MigrationFixture,
) {
	let fixture = fresh_database.await;
	fixture.migrate().await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let accepts_descriptor = async |descriptor| {
		contract_accepts(&pool, "aidash_descriptor_is_valid", vec![descriptor]).await
	};
	for operation in [
		"drive_publish",
		"drive_publish_status",
		"drive_search",
		"drive_copy",
	] {
		let descriptor = serde_json::to_value(
			aidash_domain::tool::providers::core_descriptor("aidash://fixture", operation).unwrap(),
		)
		.unwrap();
		assert!(accepts_descriptor(descriptor.clone()).await, "{operation}");
		let mut wrong = descriptor;
		wrong["tier"] = if matches!(operation, "drive_search" | "drive_copy") {
			json!("sandboxed")
		} else {
			json!("builtin")
		};
		assert!(!accepts_descriptor(wrong).await, "{operation}");
	}
	let agent = |remove_default| {
		json!({"model":{"id":"model","version":"1.0.0"},
			"instructions":"Work","remove_default":remove_default})
	};
	let accepts_agent = async |remove_default| {
		contract_accepts(
			&pool,
			"aidash_agent_bindings_is_valid",
			vec![agent(remove_default)],
		)
		.await
	};
	assert!(accepts_agent(json!(["file_search", "drive_search"])).await);
	assert!(!accepts_agent(json!(["drive_search", "drive_search"])).await);
	// drive_copy is a default of its own (#1168, execution 0185).
	assert!(accepts_agent(json!(["drive_copy"])).await);
	assert!(accepts_agent(json!(["attachment_copy", "drive_search", "drive_copy"])).await);
	assert!(!accepts_agent(json!(["drive_copy", "drive_copy"])).await);
}

/// `registry/0083_keyless_openai_compatible` and
/// `knowledge/0061_keyless_openai_compatible` (#1169): stored Keyless model and
/// embedding definitions, and pending requests, name `openai_compatible`; a
/// Keyless model loses its explicit `cache_mode`; definitions with a grant keep
/// their bytes; and the reverse restores `openrouter` (models) and `openai`
/// (embeddings).
#[rstest]
#[tokio::test]
async fn keyless_definitions_move_to_openai_compatible_and_reverse(
	#[future] fresh_database: MigrationFixture,
) {
	// Arrange: definitions stored before the migrations.
	let fixture = fresh_database.await;
	fixture
		.migrate_excluding(&[
			("registry", "0083_keyless_openai_compatible"),
			("registry", "0096_model_config_keys"),
			("registry", "0097_remove_plugin_and_completion_limits"),
			("knowledge", "0061_keyless_openai_compatible"),
			("knowledge", "0062_thread_index_fallback"),
			("knowledge", "0063_deletion_marks"),
			("knowledge", "0064_memory_read_source_lifetime"),
		])
		.await;
	fixture.tenant_root("acme").await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let entry = |id: &str, kind: &str, config: serde_json::Value| json!({"id":id,"version":"1.0.0","kind":kind,"name":{"en":id},"description":{"en":"Fixture"},"config":config});
	// These rows predate registry/0096, so they use the then-allowed key.
	let keyless_model = entry(
		"keyless-model",
		"model",
		json!({"provider":"openrouter","model_id":"anthropic/fixture","endpoint":"http://127.0.0.1:1/v1","context_window":32768,"max_output_tokens":4096,"modalities":["text"],"cost":{},"cache_mode":"explicit"}),
	);
	let byok_model = entry(
		"byok-model",
		"model",
		json!({"provider":"openrouter","provider_credential":"openrouter","model_id":"anthropic/fixture","endpoint":"https://openrouter.ai/api/v1","context_window":32768,"max_output_tokens":4096,"modalities":["text"],"cost":{},"cache_mode":"explicit"}),
	);
	let keyless_embedding = |id: &str, provider: &str| {
		entry(
			id,
			"embedding",
			json!({"provider":provider,"endpoint":"http://127.0.0.1:1/v1","model":"fixture","model_version":"1","dimensions":3}),
		)
	};
	let byok_embedding = entry(
		"byok-embedding",
		"embedding",
		json!({"provider":"openrouter","provider_credential":"openrouter","endpoint":"https://openrouter.ai/api/v1","model":"vendor/fixture","model_version":"1","dimensions":3}),
	);
	let definitions = [
		keyless_model.clone(),
		byok_model.clone(),
		keyless_embedding("openrouter-embedding", "openrouter"),
		keyless_embedding("openai-embedding", "openai"),
		byok_embedding.clone(),
	];
	let mut tx = aidash_server::database::scope::begin_fixture_deployment(&pool)
		.await
		.unwrap();
	for definition in &definitions {
		sqlx::query(
			"INSERT INTO registry (tenant,id,version,kind,metadata) VALUES ('acme',$1,'1.0.0',$2,$3)",
		)
		.bind(definition["id"].as_str().unwrap())
		.bind(definition["kind"].as_str().unwrap())
		.bind(definition)
		.execute(&mut *tx)
		.await
		.unwrap();
	}
	sqlx::query("INSERT INTO registry_requests (tenant,principal,key,request,entity_id) VALUES ('acme','alice',$1,$2,'keyless-model')")
		.bind(Uuid::new_v4())
		.bind(&keyless_model)
		.execute(&mut *tx)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	let stored = async || {
		let mut tx = aidash_server::database::scope::begin_fixture_deployment(&pool)
			.await
			.unwrap();
		let rows: Vec<(String, serde_json::Value)> =
			sqlx::query_as("SELECT id, metadata -> 'config' FROM registry WHERE tenant = 'acme' AND id IN ('keyless-model','byok-model','openrouter-embedding','openai-embedding','byok-embedding')")
				.fetch_all(&mut *tx)
				.await
				.unwrap();
		let request: serde_json::Value = sqlx::query_scalar(
			"SELECT request -> 'config' FROM registry_requests WHERE tenant = 'acme' AND entity_id = 'keyless-model'",
		)
		.fetch_one(&mut *tx)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		(
			rows.into_iter()
				.collect::<std::collections::BTreeMap<_, _>>(),
			request,
		)
	};

	// Act: apply through 0096 without #1210's provider-maximum rewrite, which
	// this test's reverse path is not about.
	fixture
		.migrate_excluding(&[("registry", "0106_reply_room")])
		.await;

	// Assert: Keyless definitions say so; granted ones keep their bytes.
	let (configs, request) = stored().await;
	assert_eq!(configs["keyless-model"]["provider"], "openai_compatible");
	assert!(configs["keyless-model"].get("cache_mode").is_none());
	assert_eq!(request["provider"], "openai_compatible");
	assert!(request.get("cache_mode").is_none());
	assert_eq!(
		configs["openrouter-embedding"]["provider"],
		"openai_compatible"
	);
	assert_eq!(configs["openai-embedding"]["provider"], "openai_compatible");
	assert_eq!(configs["byok-model"], byok_model["config"]);
	assert_eq!(configs["byok-embedding"], byok_embedding["config"]);
	let mut tx = aidash_server::database::scope::begin_fixture_deployment(&pool)
		.await
		.unwrap();
	let index_check: String = sqlx::query_scalar("SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE conrelid = 'semantic_indexes'::regclass AND conname = 'semantic_indexes_revision'")
		.fetch_one(&mut *tx)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	assert!(index_check.contains("'openai_compatible'::text"));

	// Act and Assert: the reverse restores the providers each kind accepted.
	let source =
		FilesystemSource::new(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"));
	let registry = source
		.get_migration("registry", "0083_keyless_openai_compatible")
		.await
		.unwrap();
	let knowledge = source
		.get_migration("knowledge", "0061_keyless_openai_compatible")
		.await
		.unwrap();
	let mut executor = DatabaseMigrationExecutor::new(fixture.connection.clone());
	executor
		.rollback_migrations(&[registry.clone(), knowledge.clone()])
		.await
		.unwrap();
	let (configs, request) = stored().await;
	assert_eq!(configs["keyless-model"]["provider"], "openrouter");
	assert_eq!(request["provider"], "openrouter");
	assert_eq!(configs["openrouter-embedding"]["provider"], "openai");
	assert_eq!(configs["openai-embedding"]["provider"], "openai");
	assert_eq!(configs["byok-model"], byok_model["config"]);
	executor
		.apply_migrations(&[registry, knowledge])
		.await
		.unwrap();
	let (configs, _) = stored().await;
	assert_eq!(configs["keyless-model"]["provider"], "openai_compatible");
	pool.close().await;
}

/// The new write contract is enforced by PostgreSQL, even outside the worker.
#[rstest]
#[tokio::test]
async fn model_call_usage_requires_one_owner_after_upgrade(
	#[future] fresh_database: MigrationFixture,
) {
	let fixture = fresh_database.await;
	fixture
		.migrate_before_goals(&[
			("execution", "0155_model_calls"),
			("execution", "0156_model_call_state"),
			("execution", "0157_stdio_session_recheck"),
			("execution", "0160_stdio_session_model_state"),
			("execution", "0161_generation_subnode_cleanup"),
			("execution", "0162_scope_host_debits"),
			("execution", "0163_scope_host_debit_state"),
			("execution", "0164_model_call_recovery"),
			("execution", "0165_background_time_limit"),
			("execution", "0166_scope_connection_debits"),
			("execution", "0167_activation_stream_position"),
			("execution", "0168_activation_stream_model_state"),
			("execution", "0169_auxiliary_dispatch_deployment"),
			("execution", "0170_setting_requests"),
			("execution", "0171_setting_requests_state"),
			("execution", "0172_artifact_file_retention"),
			("execution", "0185_handover_previews"),
			("execution", "0186_handover_previews_state"),
			("execution", "0187_plugin_data_file_count"),
			("execution", "0197_unorder_runs"),
			("execution", "0198_unordered_run_bindings"),
			("execution", "0199_unpin_live_previews"),
			("execution", "0200_detach_run_area_bindings"),
			("execution", "0201_retire_area_holds"),
			("execution", "0202_tus_uploads"),
			("execution", "0203_tus_upload_model_state"),
			("execution", "0204_drive_copy_contract"),
			("execution", "0205_capacity_limits"),
			("execution", "0206_capacity_limits_state"),
			("execution", "0207_dependency_outages"),
			("execution", "0208_dependency_outages_state"),
			("execution", "0220_drive_read_dependencies"),
			("execution", "0221_drive_read_dependencies_state"),
			("execution", "0225_task_execution_pods"),
			("execution", "0226_task_execution_pod_state"),
			("execution", "0235_task_layer_fold"),
			("execution", "0236_task_layer_fold_state"),
			("execution", "0237_completion_fold_leftovers"),
			("execution", "0238_completion_fold_leftovers_state"),
			("execution", "0209_reopen_judge"),
			("execution", "0210_conducted_members"),
			("execution", "0211_question_recipient"),
			("execution", "0212_conducted_members_state"),
			("execution", "0213_addressed_question_run_scope"),
			("execution", "0239_merge_topology_and_task_layers"),
			("execution", "0239_completion_attachment_limits"),
			("execution", "0240_generation_actual_usage"),
			("execution", "0241_generation_actual_usage_state"),
			("execution", "0242_external_agent_history"),
			("execution", "0243_external_agent_history_state"),
			("execution", "0244_external_agent_sign_in"),
			("execution", "0245_external_agent_sign_in_state"),
			("execution", "0246_model_relations"),
			("execution", "0246_merge_topology_and_actual_usage"),
			("execution", "0247_task_layer_sources"),
			("execution", "0248_task_layer_release"),
			("execution", "0249_task_capacity_waits"),
			("execution", "0250_invocation_unrecorded"),
			("execution", "0251_invocation_unrecorded_state"),
			("execution", "0252_task_layer_unsaved"),
			("execution", "0253_inference_attempt_throttle"),
			("execution", "0254_task_pod_reservation"),
			("execution", "0255_task_capacity_wait_kind"),
			("execution", "0256_subnode_journal"),
			("execution", "0274_execution_cell_keys"),
			("execution", "0275_merge_subnode_journal_and_cells"),
			("execution", "0284_workload_egress_credentials"),
			("execution", "0285_gateway_row_locks"),
			("execution", "0286_merge_collaboration_execution_heads"),
			("execution", "0287_subnode_journal_index_state"),
			("execution", "0288_subnode_journal_primary_key_state"),
			("execution", "0289_journal_and_egress_constraint_state"),
			("execution", "0290_remote_preview_read_locks"),
			("execution", "0291_journal_tenant_roots"),
			("execution", "0292_egress_service_version"),
			("execution", "0293_egress_attachment_deadline"),
			("execution", "0294_task_layer_captures"),
			("execution", "0295_task_layer_captures_state"),
			("execution", "0296_tenant_references"),
			("execution", "0297_task_layer_storage"),
			("execution", "0298_merge_topology_and_model_relations"),
			("execution", "0299_task_layer_preservation_blocked"),
			("execution", "0247_external_agent_exchange_tenant"),
			("execution", "0300_merge_topology_and_external_agent_tenant"),
			("execution", "0301_layer_capture_relation"),
			("execution", "0302_egress_credential_relations"),
			("execution", "0303_provider_usage"),
			("execution", "0304_provider_usage_state"),
			("execution", "0303_context_journals"),
			("execution", "0303_task_pod_base_update"),
			("execution", "0304_context_journals_state"),
			("execution", "0301_task_layer_state_machines"),
			("execution", "0302_task_layer_state_machines_state"),
			("execution", "0303_task_layer_copy_and_fold"),
			("execution", "0304_task_layer_copy_and_fold_state"),
			("execution", "0305_event_publication"),
			("execution", "0306_upload_transfer_leases"),
			("execution", "0307_placement_wait_indexes"),
			("execution", "0308_placement_wait_fence"),
			("execution", "0303_cache_diagnostics"),
			("execution", "0304_cache_retention"),
			("execution", "0309_merge_placement_and_cache"),
			("execution", "0310_ask_delivery"),
			("execution", "0310_merge_placement_and_journals"),
			("execution", "0310_merge_task_pod_base_update"),
			("execution", "0310_run_causes"),
			("execution", "0311_run_leases"),
			("execution", "0312_run_inbox_heads"),
			("execution", "0313_card_heads"),
			("execution", "0314_settle_requests"),
			("execution", "0315_trigger_locks"),
			("execution", "0316_card_effects"),
			("execution", "0317_run_interventions"),
			("execution", "0318_merge_runner_and_card_writer"),
			("execution", "0319_merge_interventions_and_runner"),
			("execution", "0320_merge_ask_delivery"),
			("execution", "0321_merge_context_journals"),
			("execution", "0322_merge_provider_usage"),
			("execution", "0323_task_settlements"),
			("execution", "0324_external_agent_profile_holds"),
			("execution", "0325_external_agent_profile_holds_state"),
			("execution", "0326_settle_wait_state"),
			("execution", "0327_conductor_request_ledgers"),
			("execution", "0328_blob_deletion_fencing"),
			("execution", "0329_checkpoint_trees"),
			("execution", "0330_checkpoint_trees_state"),
			("execution", "0331_activation_wake_schedule"),
			("execution", "0332_card_judge_requests"),
			("execution", "0333_drive_job_staging"),
			("execution", "0334_drive_job_staging_state"),
			("execution", "0335_journal_maintenance"),
			("execution", "0336_cancelled_failure_delivery_backoff"),
			("execution", "0337_pod_heartbeats"),
			("execution", "0338_staging_claims"),
			("execution", "0339_pinned_definition_locks"),
		])
		.await;
	let tenant = "call-owner";
	fixture.tenant_root(tenant).await;
	let scratch = fixture.scratch_space(tenant).await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let node = aidash_domain::nodes::NodeName::derived(tenant).to_string();
	let (thread, run, historical) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
	let mut seed_tx = aidash_server::database::native::Pool::from(pool.clone())
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	aidash_server::database::lock_order::execute_fresh_row(
		&mut *seed_tx,
		aidash_server::database::lock_order::LockResource::Threads,
		aidash_server::database::lock_order::LockKey::Uuid(thread),
		None,
		|insert| {
			insert
				.columns([
					"id",
					"tenant",
					"node",
					"title",
					"revision",
					"scratch_space_id",
					"created_by",
				])
				.from_subquery(
					Query::select()
						.expr(Expr::value(thread))
						.expr(Expr::value(tenant))
						.expr(Expr::value(node.as_str()))
						.expr(Expr::value("Pre-upgrade"))
						.expr(Expr::value(0_i64))
						.expr(Expr::value(scratch))
						.expr(Expr::value("alice"))
						.to_owned(),
				);
		},
	)
	.await
	.unwrap();
	aidash_server::database::lock_order::execute_fresh_row(
		&mut *seed_tx,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		aidash_server::database::lock_order::LockKey::Uuid(run),
		None,
		|insert| {
			insert
				.columns([
					"id",
					"tenant",
					"task_id",
					"thread_id",
					"node",
					"home_node",
					"agent_id",
					"agent_version",
					"phase",
					"control",
					"pending",
				])
				.from_subquery(
					Query::select()
						.expr(Expr::value(run))
						.expr(Expr::value(tenant))
						.expr(Expr::value(Uuid::new_v4()))
						.expr(Expr::value(thread))
						.expr(Expr::value(node.as_str()))
						.expr(Expr::value(format!("aidash://migration/{node}")))
						.expr(Expr::value("agent"))
						.expr(Expr::value("1"))
						.expr(Expr::value("WAITING"))
						.expr(Expr::value("ACTIVE"))
						.expr(Expr::value(
							json!({"data":{"reason":"task_wait"},"state_version":1}),
						))
						.to_owned(),
				);
		},
	)
	.await
	.unwrap();
	seed_tx.commit().await.unwrap();
	sqlx::query(
		"INSERT INTO inference_usage
		 (attempt_id, tenant, run_id, lease_token, response_epoch, model_id, model_version,
		  projection_version, harness_contract, estimator, estimator_version, estimated_tokens, estimate_confidence, purpose, outcome)
		 VALUES ($1, $2, $3, $1, 0, 'fixture', '1', 3, 1, 'bytes', 1, 9, 'conservative', 'main', 'dispatched')",
	).bind(historical).bind(tenant).bind(run).execute(&pool).await.unwrap();

	fixture.migrate().await;
	let updated = sqlx::query(
		"UPDATE inference_usage SET outcome = 'unknown', completed_at = now()
		 WHERE attempt_id = $1 AND stint_id IS NULL AND model_call_id IS NULL
         AND estimated_tokens = 9 AND estimator = 'bytes' AND estimator_version = 1
         AND estimate_confidence = 'conservative' AND calibration_sample IS FALSE",
	)
	.bind(historical)
	.execute(&pool)
	.await
	.unwrap();
	assert_eq!(updated.rows_affected(), 1);

	let model_call = Uuid::new_v4();
	sqlx::query(
		"INSERT INTO model_calls
		 (id, tenant, node, purpose, model_id, model_version, request_digest, started_at)
		 VALUES ($1, $2, $3, 'workbench_test', 'fixture', '1', $4, now())",
	)
	.bind(model_call)
	.bind(tenant)
	.bind(node)
	.bind(format!("sha256:{}", "0".repeat(64)))
	.execute(&pool)
	.await
	.unwrap();
	let usage = |stint: Option<Uuid>, call: Option<Uuid>| {
		sqlx::query(
			"INSERT INTO inference_usage
			 (attempt_id, tenant, lease_token, response_epoch, model_id, model_version, projection_version, harness_contract,
			  purpose, outcome, stint_id, model_call_id)
			 VALUES ($1, $2, $1, 0, 'fixture', '1', 3, 1, 'main', 'dispatched', $3, $4)",
		)
		.bind(Uuid::new_v4())
		.bind(tenant)
		.bind(stint)
		.bind(call)
	};
	// A Stint link needs a Run id for its composite FK to check the owner.
	for (stint, call) in [
		(None, None),
		(Some(Uuid::new_v4()), None),
		(Some(Uuid::new_v4()), Some(model_call)),
	] {
		let error = usage(stint, call).execute(&pool).await.unwrap_err();
		assert_eq!(
			error.as_database_error().unwrap().code().as_deref(),
			Some("23514")
		);
	}
	usage(None, Some(model_call)).execute(&pool).await.unwrap();
	let checked: (bool, bool) = sqlx::query_as(
		"SELECT relrowsecurity, relforcerowsecurity FROM pg_class WHERE oid = 'model_calls'::regclass",
	)
	.fetch_one(&pool)
	.await
	.unwrap();
	assert_eq!(checked, (true, true));

	let source = FilesystemSource::new(fixture.directory.path().join("migrations"));
	let recovery = source
		.get_migration("execution", "0164_model_call_recovery")
		.await
		.unwrap();
	let mut executor = DatabaseMigrationExecutor::new(fixture.connection.clone());
	executor
		.rollback_migrations(std::slice::from_ref(&recovery))
		.await
		.unwrap();
	let mut usage = Query::select();
	usage
		.from("inference_usage")
		.and_where(Expr::col("model_call_id").eq(Expr::value(model_call)));
	let retained: Uuid = sqlx::query_scalar(
		&usage
			.clone()
			.column("model_call_id")
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(&pool)
	.await
	.unwrap();
	assert_eq!(retained, model_call);
	executor.apply_migrations(&[recovery]).await.unwrap();
	let pending: bool = sqlx::query_scalar(
		&usage
			.column("late_report_pending")
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(&pool)
	.await
	.unwrap();
	assert!(
		!pending,
		"upgraded reports start with no late settlement pending"
	);
}

/// ADR 0245 (#1933): `0303_provider_usage` keeps every historical Request
/// Estimate and lets new Usage Records omit one. Reversal refuses while such a
/// record exists instead of synthesizing estimates or deleting billing rows,
/// and the refusal changes no schema. Without one, reversal restores the
/// calibration sample table with its original index and check, keeps the
/// historical record, and the migrations reapply.
#[rstest]
#[tokio::test]
async fn provider_usage_rollback_keeps_usage_and_refuses_records_without_estimates(
	#[future] fresh_database: MigrationFixture,
) {
	// Arrange: a Run with a Usage Record written before 0303.
	let fixture = fresh_database.await;
	fixture
		.migrate_excluding(&[
			("execution", "0303_provider_usage"),
			("execution", "0304_provider_usage_state"),
		])
		.await;
	let tenant = "usage-owner";
	fixture.tenant_root(tenant).await;
	let scratch = fixture.scratch_space(tenant).await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let node = aidash_domain::nodes::NodeName::derived(tenant).to_string();
	let (thread, run, historical, current) = (
		Uuid::new_v4(),
		Uuid::new_v4(),
		Uuid::new_v4(),
		Uuid::new_v4(),
	);
	{
		let mut tx = aidash_server::database::native::Pool::from(pool.clone())
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
		aidash_server::database::lock_order::execute_fresh_row(
			&mut *tx,
			aidash_server::database::lock_order::LockResource::Threads,
			aidash_server::database::lock_order::LockKey::Uuid(thread),
			None,
			|insert| {
				insert
					.columns(
						[
							"id",
							"tenant",
							"node",
							"title",
							"revision",
							"scratch_space_id",
							"created_by",
						]
						.map(reinhardt::query::Alias::new),
					)
					.values_panic([
						reinhardt::query::Expr::value(thread),
						reinhardt::query::Expr::value(tenant),
						reinhardt::query::Expr::value(node.as_str()),
						reinhardt::query::Expr::value("Pre-upgrade"),
						reinhardt::query::Expr::value(0_i64),
						reinhardt::query::Expr::value(scratch),
						reinhardt::query::Expr::value("alice"),
					]);
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}
	{
		let mut tx = aidash_server::database::native::Pool::from(pool.clone())
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
		aidash_server::database::lock_order::execute_fresh_row(
			&mut *tx,
			aidash_server::database::lock_order::LockResource::TaskExecutions,
			aidash_server::database::lock_order::LockKey::Uuid(run),
			None,
			|insert| {
				insert
					.columns(
						[
							"id",
							"tenant",
							"task_id",
							"thread_id",
							"node",
							"home_node",
							"agent_id",
							"agent_version",
							"phase",
							"control",
							"pending",
						]
						.map(reinhardt::query::Alias::new),
					)
					.values_panic([
						reinhardt::query::Expr::value(run),
						reinhardt::query::Expr::value(tenant),
						reinhardt::query::Expr::value(Uuid::new_v4()),
						reinhardt::query::Expr::value(thread),
						reinhardt::query::Expr::value(node.as_str()),
						reinhardt::query::Expr::value(format!("aidash://migration/{node}")),
						reinhardt::query::Expr::value("agent"),
						reinhardt::query::Expr::value("1"),
						reinhardt::query::Expr::value("WAITING"),
						reinhardt::query::Expr::value("ACTIVE"),
						reinhardt::query::Expr::value(
							json!({"data":{"reason":"task_wait"},"state_version":1}),
						),
					]);
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}
	// Both usage records belong to the same open Stint.
	let stint = Uuid::new_v4();
	let insert = Query::insert()
		.into_table(Alias::new("stints"))
		.columns(
			[
				"id",
				"tenant",
				"run_id",
				"agent_id",
				"agent_version",
				"node",
				"started_at",
			]
			.map(Alias::new),
		)
		.values_panic::<_, reinhardt::query::Value>([
			stint.into(),
			tenant.into(),
			run.into(),
			"agent".into(),
			"1".into(),
			node.clone().into(),
			chrono::Utc::now().into(),
		])
		.to_string(PostgresQueryBuilder);
	fixture.connection.execute(&insert, vec![]).await.unwrap();
	sqlx::query(
		"INSERT INTO inference_usage
		 (attempt_id, tenant, run_id, lease_token, response_epoch, model_id, model_version,
		  projection_version, harness_contract, estimator, estimator_version, estimated_tokens, estimate_confidence, purpose, outcome)
		 VALUES ($1, $2, $3, $1, 0, 'fixture', '1', 3, 1, 'bytes', 1, 9, 'conservative', 'main', 'dispatched')",
	)
	.bind(historical)
	.bind(tenant)
	.bind(run)
	.execute(&pool)
	.await
	.unwrap();
	fixture.migrate().await;
	// The current writer records usage without a local estimate.
	sqlx::query(
		"INSERT INTO inference_usage
		 (attempt_id, tenant, run_id, lease_token, response_epoch, model_id, model_version,
		  projection_version, harness_contract, purpose, outcome)
		 VALUES ($1, $2, $3, $1, 0, 'fixture', '1', 3, 1, 'main', 'dispatched')",
	)
	.bind(current)
	.bind(tenant)
	.bind(run)
	.execute(&pool)
	.await
	.unwrap();
	let historical_estimate = || {
		sqlx::query_scalar::<_, i64>(
			"SELECT count(*) FROM inference_usage
			 WHERE attempt_id = $1 AND estimated_tokens = 9 AND estimator = 'bytes'
			 AND estimator_version = 1 AND estimate_confidence = 'conservative'
			 AND calibration_sample IS FALSE",
		)
		.bind(historical)
	};
	let nullable = || {
		sqlx::query_scalar::<_, String>(
			"SELECT is_nullable::text FROM information_schema.columns
			 WHERE table_schema = 'public' AND table_name = 'inference_usage'
			 AND column_name = 'estimated_tokens'",
		)
	};
	let calibration_table = || {
		sqlx::query_scalar::<_, i64>(
			"SELECT count(*) FROM pg_catalog.pg_tables
			 WHERE schemaname = 'public' AND tablename = 'estimate_calibration_samples'",
		)
	};
	assert_eq!(historical_estimate().fetch_one(&pool).await.unwrap(), 1);
	assert_eq!(calibration_table().fetch_one(&pool).await.unwrap(), 0);

	// Act: a role without BYPASSRLS runs the guard, then the graph reverses.
	let role = format!("usage_reader_{}", Uuid::new_v4().simple());
	sqlx::raw_sql(&format!(
		"CREATE ROLE {role} NOSUPERUSER NOBYPASSRLS; GRANT SELECT ON public.inference_usage TO {role};"
	))
	.execute(&pool)
	.await
	.unwrap();
	let guard = std::fs::read_to_string(
		PathBuf::from(env!("CARGO_MANIFEST_DIR"))
			.join("migrations/execution/sql/backward/0303_provider_usage.sql"),
	)
	.unwrap();
	let mut tx = pool.begin().await.unwrap();
	sqlx::query(&format!("SET LOCAL ROLE {role}"))
		.execute(&mut *tx)
		.await
		.unwrap();
	let scoped = sqlx::raw_sql(&guard).execute(&mut *tx).await.unwrap_err();
	tx.rollback().await.unwrap();
	let source = FilesystemSource::new(fixture.directory.path().join("migrations"));
	let state = source
		.get_migration("execution", "0304_provider_usage_state")
		.await
		.unwrap();
	let usage = source
		.get_migration("execution", "0303_provider_usage")
		.await
		.unwrap();
	let mut executor = DatabaseMigrationExecutor::new(fixture.connection.clone())
		.with_migration_history(source.all_migrations().await.unwrap());
	executor
		.rollback_migrations(std::slice::from_ref(&state))
		.await
		.unwrap();
	let refused = executor
		.rollback_migrations(std::slice::from_ref(&usage))
		.await
		.unwrap_err()
		.to_string();

	// Assert: both refusals name the record; no row or column changed.
	assert_eq!(
		scoped.as_database_error().unwrap().code().as_deref(),
		Some("55000"),
		"{scoped}"
	);
	for error in [scoped.to_string(), refused] {
		assert!(
			error.contains("0303_provider_usage cannot be reversed: 1 Usage Records"),
			"{error}"
		);
	}
	let kept: i64 =
		sqlx::query_scalar("SELECT count(*) FROM inference_usage WHERE attempt_id IN ($1, $2)")
			.bind(historical)
			.bind(current)
			.fetch_one(&pool)
			.await
			.unwrap();
	assert_eq!(kept, 2);
	assert_eq!(historical_estimate().fetch_one(&pool).await.unwrap(), 1);
	assert_eq!(nullable().fetch_one(&pool).await.unwrap(), "YES");
	assert_eq!(calibration_table().fetch_one(&pool).await.unwrap(), 0);

	// Act: with only estimated records left, reversal and reapplication succeed.
	sqlx::query("DELETE FROM inference_usage WHERE attempt_id = $1")
		.bind(current)
		.execute(&pool)
		.await
		.unwrap();
	executor
		.rollback_migrations(std::slice::from_ref(&usage))
		.await
		.unwrap();

	// Assert: NOT NULL and the calibration table's index and check are back.
	assert_eq!(historical_estimate().fetch_one(&pool).await.unwrap(), 1);
	assert_eq!(nullable().fetch_one(&pool).await.unwrap(), "NO");
	let restored: (i64, i64) = sqlx::query_as(
		"SELECT
		   (SELECT count(*) FROM pg_catalog.pg_indexes WHERE schemaname = 'public'
		     AND indexname = 'idx_estimate_calibration_samples_upstream_mode_4fd2ade9d4cc0c95'),
		   (SELECT count(*) FROM pg_catalog.pg_constraint
		     WHERE conrelid = 'estimate_calibration_samples'::regclass
		     AND conname = 'estimate_calibration_samples_counts')",
	)
	.fetch_one(&pool)
	.await
	.unwrap();
	assert_eq!(restored, (1, 1));
	executor.apply_migrations(&[usage, state]).await.unwrap();
	assert_eq!(nullable().fetch_one(&pool).await.unwrap(), "YES");
	assert_eq!(calibration_table().fetch_one(&pool).await.unwrap(), 0);
	assert_eq!(historical_estimate().fetch_one(&pool).await.unwrap(), 1);
}

#[rstest]
#[tokio::test]
async fn task_model_approval_migration_widens_only_within_the_tenant(
	#[future] fresh_database: MigrationFixture,
) {
	let fixture = fresh_database.await;
	fixture
		.migrate_excluding(&[
			("identity", "0119_model_approval_scope"),
			("identity", "0120_oauth_client_provider"),
			("identity", "0124_site_signins"),
			("identity", "0125_site_signins_rls"),
			("identity", "0126_site_signins_state"),
		])
		.await;
	for tenant in ["acme", "other"] {
		fixture.tenant_root(tenant).await;
	}
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let mut tx = aidash_server::database::scope::begin_fixture_deployment(&pool)
		.await
		.unwrap();
	sqlx::query(
		"INSERT INTO authorization_bundles (tenant, revision, document) VALUES ('acme', 1, $1)",
	)
	.bind(json!({"tenant":"acme","subjects":{},"policies":[]}))
	.execute(&mut *tx)
	.await
	.unwrap();
	let home = aidash_domain::nodes::NodeName::derived("acme");
	let second = aidash_domain::nodes::NodeName::derived("second").to_string();
	sqlx::query("INSERT INTO node_names (name,tenant,created_at) VALUES ($1,'acme',now())")
		.bind(&second)
		.execute(&mut *tx)
		.await
		.unwrap();
	sqlx::query("INSERT INTO nodes (name,tenant,label,is_default,created_at,created_by_kind) VALUES ($1,'acme','Second',false,now(),'deployment_administrator')").bind(&second).execute(&mut *tx).await.unwrap();
	let model = json!({"id":"task-model-test","version":"1.0.0","kind":"model","name":{"en":"Model"},"description":{"en":"Fixture"},"config":{"provider":"openrouter","model_id":"fixture","endpoint":"http://127.0.0.1:1/v1","context_window":32768,"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}}});
	sqlx::query("INSERT INTO registry (tenant,id,version,kind,metadata) VALUES ('acme','task-model-test','1.0.0','model',$1)").bind(model).execute(&mut *tx).await.unwrap();
	sqlx::query("INSERT INTO authorization_catalog (tenant,node,entry_id,entry_version,enabled,revision,scope) VALUES ('acme',$1,'task-model-test','1.0.0',true,1,'node')").bind(home.as_str()).execute(&mut *tx).await.unwrap();
	tx.commit().await.unwrap();
	fixture.migrate().await;
	let mut tx = aidash_server::database::scope::begin_fixture_deployment(&pool)
		.await
		.unwrap();
	let rows:Vec<(String,String,String,bool,i64)>=sqlx::query_as("SELECT tenant,node,scope,enabled,revision FROM authorization_catalog WHERE entry_id='task-model-test' ORDER BY revision").fetch_all(&mut *tx).await.unwrap();
	assert_eq!(
		rows,
		vec![
			("acme".into(), second, "deployment".into(), true, 1),
			(
				"acme".into(),
				home.to_string(),
				"deployment".into(),
				true,
				2
			)
		]
	);
	let changed:i64=sqlx::query_scalar("SELECT count(*) FROM authorization_catalog_history WHERE entry_id='task-model-test' AND actor='migration:identity/0119_model_approval_scope'").fetch_one(&mut *tx).await.unwrap();
	assert_eq!(changed, 2);
}

#[rstest]
#[tokio::test]
async fn card_numbers_follow_creation_order_and_continue_after_upgrade(
	#[future] fresh_database: MigrationFixture,
) {
	let fixture = fresh_database.await;
	fixture
		.migrate_excluding(&[("identity", "0131_thread_card_defaults")])
		.await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let tenant = "card-upgrade";
	fixture.tenant_root(tenant).await;
	let scratch = fixture.scratch_space(tenant).await;
	let node = aidash_domain::nodes::NodeName::derived(tenant);
	let insert_card = async |id: u128, at: f64| -> Result<(), aidash_server::Error> {
		let card_id = Uuid::from_u128(id);
		let mut tx = aidash_server::database::native::Pool::from(pool.clone())
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await?;
		aidash_server::database::lock_order::execute_fresh_row(
			&mut *tx,
			aidash_server::database::lock_order::LockResource::Threads,
			aidash_server::database::lock_order::LockKey::Uuid(card_id),
			None,
			|insert| {
				insert
					.columns([
						"tenant",
						"node",
						"title",
						"scratch_space_id",
						"created_by",
						"id",
						"created_at",
					])
					.from_subquery(
						Query::select()
							.expr(Expr::value(tenant))
							.expr(Expr::value(node.as_str()))
							.expr(Expr::value("Card"))
							.expr(Expr::value(scratch))
							.expr(Expr::value("alice"))
							.expr(Expr::value(card_id))
							.expr(Expr::cust(format!("to_timestamp({at})")))
							.to_owned(),
					);
			},
		)
		.await?;
		tx.commit().await
	};
	for (id, at) in [(2, 1.0_f64), (3, 0.0), (1, 1.0)] {
		insert_card(id, at).await.unwrap();
	}
	fixture.migrate().await;
	let (first, second) = tokio::join!(insert_card(4, 0.0), insert_card(5, 0.0));
	first.unwrap();
	second.unwrap();
	let cards: Vec<(Uuid, i64, bool)> = sqlx::query_as(
		"SELECT id, card_number, conducted FROM threads WHERE tenant = $1 ORDER BY card_number",
	)
	.bind(tenant)
	.fetch_all(&pool)
	.await
	.unwrap();
	assert_eq!(
		cards[..3],
		[(3, 1), (1, 2), (2, 3)].map(|(id, number)| (Uuid::from_u128(id), number, false))
	);
	let new = &cards[3..];
	assert_eq!(new.iter().map(|row| row.1).collect::<Vec<_>>(), [4, 5]);
	assert!(new.iter().all(|row| !row.2));
	assert_eq!(
		new.iter()
			.map(|row| row.0.as_u128())
			.collect::<BTreeSet<_>>(),
		BTreeSet::from([4, 5])
	);
}

/// Every migration except `removed` and those that come after them through
/// their dependencies, in plan order.
fn history_before(
	plan: &MigrationPlan,
	removed: &[(&str, &str)],
) -> Vec<reinhardt::db::migrations::Migration> {
	let mut excluded: BTreeSet<(String, String)> = plan
		.migrations
		.iter()
		.filter(|migration| {
			removed.iter().any(|(app, first)| {
				migration.app_label == *app && migration.name.as_str() >= *first
			})
		})
		.map(|migration| (migration.app_label.clone(), migration.name.clone()))
		.collect();
	loop {
		let before = excluded.len();
		for migration in &plan.migrations {
			if migration
				.dependencies
				.iter()
				.any(|dependency| excluded.contains(dependency))
			{
				excluded.insert((migration.app_label.clone(), migration.name.clone()));
			}
		}
		if excluded.len() == before {
			break;
		}
	}
	plan.migrations
		.iter()
		.filter(|migration| {
			!excluded.contains(&(migration.app_label.clone(), migration.name.clone()))
		})
		.cloned()
		.collect()
}

/// ADR 0138: removing Research deletes its approvals, observation records and
/// Approval Rules. Tool call and outbound approval data survives the upgrade.
#[rstest]
#[tokio::test]
async fn removing_research_deletes_web_disclosure_approvals_and_their_rules_only(
	#[future] fresh_database: MigrationFixture,
) {
	// Arrange: the history just before the Research removal.
	let fixture = fresh_database.await;
	let mut plan = MigrationPlan::new();
	plan.migrations =
		FilesystemSource::new(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"))
			.all_migrations()
			.await
			.unwrap();
	plan.sort().unwrap();
	let baseline = history_before(
		&plan,
		&[
			("execution", "0141_remove_research"),
			("identity", "0085_remove_research_approvals"),
		],
	);
	assert!(baseline.len() < plan.migrations.len());
	let mut executor = DatabaseMigrationExecutor::new(fixture.connection.clone());
	executor.apply_migrations(&baseline).await.unwrap();
	fixture.tenant_root("acme").await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let mut tx = aidash_server::database::scope::begin_fixture_deployment(&pool)
		.await
		.unwrap();
	let (disclosure, outbound) = (Uuid::new_v4(), Uuid::new_v4());
	for (id, kind) in [(disclosure, "disclosure"), (outbound, "outbound")] {
		sqlx::query("INSERT INTO core_records (id,tenant,owner,kind,state,revision,data) VALUES ($1,'acme','alice',$2,'pending',1,'{}'::jsonb)")
			.bind(id)
			.bind(kind)
			.execute(&mut *tx)
			.await
			.unwrap();
	}
	let (page_population, tool_population) = (Uuid::new_v4(), Uuid::new_v4());
	for (approval, kind) in [
		(page_population, "page_reading"),
		(tool_population, "tool_call"),
	] {
		sqlx::query("INSERT INTO approval_observation_population (approval,tenant,approval_type,kind,settlement,created_at) VALUES ($1,'acme','capability',$2,'pending',now())")
			.bind(approval)
			.bind(kind)
			.execute(&mut *tx)
			.await
			.unwrap();
	}
	for approval in [disclosure, page_population, tool_population] {
		sqlx::query("INSERT INTO approval_observations (id,tenant,approval,approval_type,workspace_id,credential_id,subject,frame,settlement,lease_revision,created_at) VALUES ($1,'acme',$2,'capability',$3,$4,'alice','{}'::jsonb,'pending',0,now())")
			.bind(Uuid::new_v4())
			.bind(approval)
			.bind(Uuid::new_v4())
			.bind(Uuid::new_v4())
			.execute(&mut *tx)
			.await
			.unwrap();
	}
	for kind in ["web_search", "page_reading", "tool_call"] {
		sqlx::query("INSERT INTO identity_approval_rules (tenant,id,subject,kind,target,effect,created_at) VALUES ('acme',$1,'alice',$2,'\"every\"'::jsonb,'allow',now())")
			.bind(Uuid::new_v4())
			.bind(kind)
			.execute(&mut *tx)
			.await
			.unwrap();
	}
	tx.commit().await.unwrap();

	// Act
	executor.apply_migrations(&plan.migrations).await.unwrap();

	// Assert
	let mut tx = aidash_server::database::scope::begin_fixture_deployment(&pool)
		.await
		.unwrap();
	let records: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM core_records")
		.fetch_all(&mut *tx)
		.await
		.unwrap();
	assert_eq!(records, [outbound]);
	let population: Vec<Uuid> =
		sqlx::query_scalar("SELECT approval FROM approval_observation_population")
			.fetch_all(&mut *tx)
			.await
			.unwrap();
	assert_eq!(population, [tool_population]);
	let observations: Vec<Uuid> = sqlx::query_scalar("SELECT approval FROM approval_observations")
		.fetch_all(&mut *tx)
		.await
		.unwrap();
	assert_eq!(observations, [tool_population]);
	let rules: Vec<String> = sqlx::query_scalar("SELECT kind FROM identity_approval_rules")
		.fetch_all(&mut *tx)
		.await
		.unwrap();
	assert_eq!(rules, ["tool_call"]);
	tx.rollback().await.unwrap();
}

/// execution 0246 (#1195): a call left `STARTED` on a Run that has ended becomes
/// `UNRECORDED`; a live Run's call stays `STARTED`, and rollback restores both.
#[rstest]
#[tokio::test]
async fn unrecorded_calls_backfill_only_ended_runs_and_reverse(
	#[future] fresh_database: MigrationFixture,
) {
	// Arrange: the history before 0246, one ended and one live Run, each with a started call.
	let fixture = fresh_database.await;
	fixture
		.migrate_excluding(&[("execution", "0250_invocation_unrecorded")])
		.await;
	let tenant = "unrecorded";
	fixture.tenant_root(tenant).await;
	let node = aidash_domain::nodes::NodeName::derived(tenant).to_string();
	let home = format!("aidash://migration/{node}");
	let scratch = fixture.scratch_space(tenant).await;
	let thread = Uuid::new_v4();
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let mut seed_tx = aidash_server::database::native::Pool::from(pool.clone())
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	aidash_server::database::lock_order::execute_fresh_row(
		&mut *seed_tx,
		aidash_server::database::lock_order::LockResource::Threads,
		aidash_server::database::lock_order::LockKey::Uuid(thread),
		None,
		|insert| {
			insert
				.columns([
					"id",
					"tenant",
					"node",
					"title",
					"revision",
					"scratch_space_id",
					"created_by",
				])
				.from_subquery(
					Query::select()
						.expr(Expr::value(thread))
						.expr(Expr::value(tenant))
						.expr(Expr::value(node.as_str()))
						.expr(Expr::value("Unrecorded"))
						.expr(Expr::value(0_i64))
						.expr(Expr::value(scratch))
						.expr(Expr::value("alice"))
						.to_owned(),
				);
		},
	)
	.await
	.unwrap();
	seed_tx.commit().await.unwrap();
	let mut keys = Vec::new();
	for phase in ["FAILED", "TOOL_CALL"] {
		let run = Uuid::new_v4();
		let mut run_tx = aidash_server::database::native::Pool::from(pool.clone())
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
		aidash_server::database::lock_order::execute_fresh_row(
			&mut *run_tx,
			aidash_server::database::lock_order::LockResource::TaskExecutions,
			aidash_server::database::lock_order::LockKey::Uuid(run),
			None,
			|insert| {
				insert
					.columns([
						"id",
						"tenant",
						"task_id",
						"thread_id",
						"node",
						"home_node",
						"agent_id",
						"agent_version",
						"phase",
						"control",
						"pending",
					])
					.from_subquery(
						Query::select()
							.expr(Expr::value(run))
							.expr(Expr::value(tenant))
							.expr(Expr::value(Uuid::new_v4()))
							.expr(Expr::value(thread))
							.expr(Expr::value(node.as_str()))
							.expr(Expr::value(home.as_str()))
							.expr(Expr::value("agent"))
							.expr(Expr::value("1"))
							.expr(Expr::value(phase))
							.expr(Expr::value("ACTIVE"))
							.expr(Expr::value(json!({"data": {}, "state_version": 1})))
							.to_owned(),
					);
			},
		)
		.await
		.unwrap();
		run_tx.commit().await.unwrap();
		let key = format!("{run}:0:0");
		sqlx::query(
			"INSERT INTO invocations (idempotency_key, run_id, tool, input, status, replay_safe, tenant) VALUES ($1, $2, 'thread_read', '{}', 'STARTED', true, $3)",
		)
		.bind(&key)
		.bind(run)
		.bind(tenant)
		.execute(&pool)
		.await
		.unwrap();
		keys.push(key);
	}
	let statuses = |pool: sqlx::PgPool, keys: Vec<String>| async move {
		let mut found = Vec::new();
		for key in keys {
			found.push(
				sqlx::query_scalar::<_, String>(
					"SELECT status FROM invocations WHERE idempotency_key = $1",
				)
				.bind(key)
				.fetch_one(&pool)
				.await
				.unwrap(),
			);
		}
		found
	};

	// Apply just the two invocation migrations. Later Task Layer migrations
	// remove columns required by the reverse of 0252.
	let source = FilesystemSource::new(fixture.directory.path().join("migrations"));
	let mut executor = DatabaseMigrationExecutor::new(fixture.connection.clone());
	let data = source
		.get_migration("execution", "0250_invocation_unrecorded")
		.await
		.unwrap();
	let state = source
		.get_migration("execution", "0251_invocation_unrecorded_state")
		.await
		.unwrap();
	executor
		.apply_migrations(&[data.clone(), state.clone()])
		.await
		.unwrap();
	assert_eq!(
		statuses(pool.clone(), keys.clone()).await,
		["UNRECORDED", "STARTED"]
	);
	executor.rollback_migrations(&[state, data]).await.unwrap();

	// Assert
	assert_eq!(statuses(pool, keys).await, ["STARTED", "STARTED"]);
}

/// A Topology document whose Work Queue lacks the `completion_criteria` that
/// #1403 made required is dropped; a current document is kept (#1428).
#[rstest]
#[tokio::test]
async fn unreadable_topologies_are_dropped(#[future] fresh_database: MigrationFixture) {
	// Arrange
	let fixture = fresh_database.await;
	fixture
		.migrate_excluding(&[
			("workspaces", "0095_drop_unreadable_topologies"),
			("workspaces", "0096_external_agent_findings_requirements"),
			("workspaces", "0097_playbooks"),
			("workspaces", "0098_duty_playbook_halt"),
			("workspaces", "0136_webhook_secret_version"),
			("workspaces", "0137_merge_webhook_secrets_and_findings"),
			("workspaces", "0138_webhook_secret_deletions"),
			("workspaces", "0139_durable_event_intake"),
			("workspaces", "0140_durable_event_intake_checks"),
		])
		.await;
	let tenant = "old-topology";
	fixture.tenant_root(tenant).await;
	let node = aidash_domain::nodes::NodeName::derived(tenant).to_string();
	let scratch = fixture.scratch_space(tenant).await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let document = |criteria: Option<&str>| {
		let mut queue = json!({"queue": "sections", "why": "Items"});
		if let Some(criteria) = criteria {
			queue["completion_criteria"] = json!(criteria);
		}
		json!({"document": {"load_balancing": [queue]}, "revision": 1, "subnode": null, "key": "k"})
	};
	let (old, current) = (Uuid::new_v4(), Uuid::new_v4());
	for (id, topology) in [(old, document(None)), (current, document(Some("Verified")))] {
		let mut tx = aidash_server::database::native::Pool::from(pool.clone())
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
		aidash_server::database::lock_order::execute_fresh_row(
			&mut *tx,
			aidash_server::database::lock_order::LockResource::Threads,
			aidash_server::database::lock_order::LockKey::Uuid(id),
			None,
			|insert| {
				insert
					.columns(
						[
							"id",
							"tenant",
							"node",
							"title",
							"revision",
							"scratch_space_id",
							"created_by",
							"topology",
						]
						.map(Alias::new),
					)
					.values_panic::<_, reinhardt::query::Value>([
						id.into(),
						tenant.into(),
						node.clone().into(),
						"Card".into(),
						0_i64.into(),
						scratch.into(),
						"alice".into(),
						topology.into(),
					]);
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}

	// Act
	fixture.migrate_excluding(&[]).await;

	// Assert
	let kept: Vec<(Uuid, bool)> =
		sqlx::query_as("SELECT id, topology IS NOT NULL FROM threads WHERE id = ANY($1)")
			.bind(vec![old, current])
			.fetch_all(&pool)
			.await
			.unwrap();
	let kept: BTreeMap<_, _> = kept.into_iter().collect();
	assert!(!kept[&old], "the old document is dropped");
	assert!(kept[&current], "a current document is kept");
}

/// A saved Topology row becomes a one-Task Playbook exactly as
/// `Playbook::from_topology` builds it, and a Thread that named it records the
/// choice (#1497, ADR 0205). A person seat and a missing `description.en` take
/// the SQL's other branches; the Tenant Configurator keeps its fixed value.
#[rstest]
#[tokio::test]
async fn saved_topologies_become_one_task_playbooks(#[future] fresh_database: MigrationFixture) {
	// Arrange: migrate before the Playbook history and seed the old shape.
	let fixture = fresh_database.await;
	fixture
		.migrate_excluding(&[
			("registry", "0119_playbooks"),
			("registry", "0120_playbooks_state"),
			("registry", "0121_playbook_tools"),
			("registry", "0123_playbook_draft_tool"),
			("registry", "0124_event_emit_tools"),
			("registry", "0125_playbook_definition_lock"),
			("registry", "0126_queue_wave_read"),
			("registry", "0127_merge_topology_and_compaction_threshold"),
			(
				"registry",
				"0128_merge_topology_and_external_agent_descriptor",
			),
			("registry", "0129_keyless_output"),
			("registry", "0129_internal_preinstalled_tools"),
			("registry", "0129_queue_resume_tool"),
			("registry", "0130_collection_tools"),
			("registry", "0131_merge_registry_tools_and_keyless_output"),
			("registry", "0132_accepted_inputs_query_policy"),
			("registry", "0133_conductor_decision_tools"),
			("registry", "0134_request_reply"),
			("registry", "0135_extraction_claims"),
			("registry", "0136_retire_memory_tools"),
			("registry", "0137_retire_memory_providers_and_normalization"),
			("registry", "0138_retire_exposure_budgets_and_unload"),
			("workspaces", "0097_playbooks"),
			("workspaces", "0098_duty_playbook_halt"),
			("workspaces", "0137_merge_webhook_secrets_and_findings"),
			("workspaces", "0138_webhook_secret_deletions"),
			("workspaces", "0139_durable_event_intake"),
			("workspaces", "0140_durable_event_intake_checks"),
		])
		.await;
	let tenant = "playbook-migration";
	fixture.tenant_root(tenant).await;
	let node = aidash_domain::nodes::NodeName::derived(tenant).to_string();
	let scratch = fixture.scratch_space(tenant).await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let books = json!({
		"participants": [
			{"id": "intake", "agent": "research@1.0.0", "why": "Send each book for writing."},
			{"id": "writer", "agent": "research@1.0.0", "why": "Write one Skill per book."},
			{"id": "collector", "agent": "research@1.0.0", "why": "Collect the finished Skills."}
		],
		"threads": [
			{"id":"submit","participants":["intake","writer"],"writers":["intake","writer"],
			 "ask":[],"pass":[["intake","writer"]],"why":"Send each book to the queue."},
			{"id":"deliver","participants":["writer","collector"],"writers":["writer","collector"],
			 "ask":[],"pass":[["writer","collector"]],"why":"Deliver each finished Skill."}
		],
		"entry_points": ["intake"], "exit_points": ["collector"],
		"why_entry_exit": "The writer takes a book and returns its Skill.",
		"load_balancing": [{
			"queue": "books", "members": ["writer"], "source": {"items": ["one.pdf"]},
			"scaling": {"max_concurrency": 2, "why_limit": "Two at once"},
			"completion_criteria": "Every book has a Skill", "why": "One item per book"
		}]
	});
	let person = json!({
		"participants": [
			{"id": "worker", "agent": "research@1.0.0", "why": "The Agent writes the result."},
			{"id": "reviewer", "person": "alice", "why": "A person checks the result."}
		],
		"threads": [{"id":"review","participants":["reviewer","worker"],"writers":["reviewer","worker"],"ask":[],"pass":[],"why":"The Agent shares the result for review."}],
		"entry_points": ["worker"], "exit_points": ["worker"],
		"why_entry_exit": "The Agent writes and returns the result."
	});
	let undocumented = json!({
		"participants": [{"id": "worker", "agent": "research@1.0.0", "why": "Writes the report."}],
		"threads": [], "entry_points": ["worker"], "exit_points": ["worker"],
		"why_entry_exit": "The Agent writes and returns the report."
	});
	// (id, entry description, old document, the description the SQL must use)
	let fixtures = [
		(
			"books-to-skills",
			json!({"en": "Turn books into Skills"}),
			books.clone(),
			"Turn books into Skills",
		),
		(
			"person-team",
			json!({"en": "A person checks"}),
			person.clone(),
			"A person checks",
		),
		(
			"undocumented-team",
			json!({"ja": "説明なし"}),
			undocumented.clone(),
			"The Agent writes and returns the report.",
		),
	];
	{
		let mut tx = aidash_server::database::scope::begin_fixture_deployment(&pool)
			.await
			.unwrap();
		for (id, description, config, _) in &fixtures {
			let entry = json!({
				"id": id,
				"version": "1.0.0",
				"kind": "topology",
				"name": {"en": id},
				"description": description,
				"config": config
			});
			sqlx::query(
				"INSERT INTO registry (tenant,id,version,kind,metadata) VALUES ($1,$2,'1.0.0','topology',$3)",
			)
			.bind(tenant)
			.bind(*id)
			.bind(&entry)
			.execute(&mut *tx)
			.await
			.unwrap();
		}
		tx.commit().await.unwrap();
	}
	let reference = json!({"id": "books-to-skills", "version": "1.0.0"});
	let chosen = Uuid::new_v4();
	let configurator = Uuid::new_v4();
	for (id, choice) in [
		(chosen, reference.clone()),
		(configurator, json!("tenant_configurator")),
	] {
		let mut tx = aidash_server::database::native::Pool::from(pool.clone())
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
		aidash_server::database::lock_order::execute_fresh_row(
			&mut *tx,
			aidash_server::database::lock_order::LockResource::Threads,
			aidash_server::database::lock_order::LockKey::Uuid(id),
			None,
			|insert| {
				insert
					.columns(
						[
							"id",
							"tenant",
							"node",
							"title",
							"revision",
							"scratch_space_id",
							"created_by",
							"saved_topology",
						]
						.map(Alias::new),
					)
					.values_panic::<_, reinhardt::query::Value>([
						id.into(),
						tenant.into(),
						node.clone().into(),
						"Card".into(),
						0_i64.into(),
						scratch.into(),
						"alice".into(),
						choice.into(),
					]);
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}

	// Act
	fixture.migrate_excluding(&[]).await;

	// Assert: every migrated document decodes, passes its own rules, and is
	// byte-for-byte what `Playbook::from_topology` builds from the old team, so
	// the SQL and the function cannot drift.
	for (id, _, config, description) in &fixtures {
		let (kind, metadata): (String, Value) =
			sqlx::query_as("SELECT kind, metadata FROM registry WHERE tenant = $1 AND id = $2")
				.bind(tenant)
				.bind(*id)
				.fetch_one(&pool)
				.await
				.unwrap();
		assert_eq!(kind, "playbook", "{id}");
		assert_eq!(metadata["kind"], "playbook", "{id}");
		let playbook = aidash_domain::playbook::Playbook::decode(&metadata["config"].to_string())
			.unwrap_or_else(|violations| panic!("{id} does not decode: {violations:?}"));
		assert!(
			playbook.violations().is_empty(),
			"{id}: {:?}",
			playbook.violations()
		);
		// The old document carries the person-owned ceiling the Topology type
		// no longer reads; dropping it is what the migration does too.
		let mut old = config.clone();
		aidash_domain::topology::drop_person_limits(&mut old);
		let old: aidash_domain::topology::Topology = serde_json::from_value(old).unwrap();
		let expected = aidash_domain::playbook::Playbook::from_topology(&old, description);
		assert_eq!(
			metadata["config"],
			serde_json::to_value(&expected).unwrap(),
			"{id}"
		);
	}

	// Assert: the queue declaration keeps its shape but loses the source and the
	// person-owned ceiling.
	let (_, books_metadata): (String, Value) = sqlx::query_as(
		"SELECT kind, metadata FROM registry WHERE tenant = $1 AND id = 'books-to-skills'",
	)
	.bind(tenant)
	.fetch_one(&pool)
	.await
	.unwrap();
	let queue = &books_metadata["config"]["tasks"][0]["topology"]["load_balancing"][0];
	assert_eq!(queue["queue"], "books");
	assert!(queue.get("source").is_none(), "the queue source is dropped");
	assert_eq!(
		queue["scaling"],
		json!({"mode": "dynamic"}),
		"the person-owned ceiling is dropped"
	);

	// Assert: the Thread records the choice, and the Configurator keeps its
	// fixed bare string.
	let playbooks: Vec<(Uuid, Value)> =
		sqlx::query_as("SELECT id, playbooks FROM threads WHERE tenant = $1 AND id = ANY($2)")
			.bind(tenant)
			.bind(vec![chosen, configurator])
			.fetch_all(&pool)
			.await
			.unwrap();
	let playbooks: BTreeMap<_, _> = playbooks.into_iter().collect();
	assert_eq!(
		playbooks[&chosen],
		json!({"use": "as_written", "items": [reference]})
	);
	assert_eq!(playbooks[&configurator], json!("tenant_configurator"));

	// Assert: the old columns are gone and the Duty's new name is in place.
	let columns: Vec<String> = sqlx::query_scalar(
		"SELECT column_name::text FROM information_schema.columns \
		 WHERE table_name IN ('threads','duties') \
		 AND column_name IN ('saved_topology','playbooks','playbook') \
		 ORDER BY column_name",
	)
	.fetch_all(&pool)
	.await
	.unwrap();
	assert_eq!(columns, ["playbook", "playbooks"]);
}

/// The guards must see all registered tools through forced tenant policies.
#[rstest]
#[tokio::test]
async fn playbook_tool_rollback_checks_registered_operations_as_a_scoped_role(
	#[future] fresh_database: MigrationFixture,
) {
	let fixture = fresh_database.await;
	fixture.migrate().await;
	let tenant = "rollback-playbooks";
	fixture.tenant_root(tenant).await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let role = format!("reader_{}", Uuid::new_v4().simple());
	// Only the Testcontainers administrator creates a role. It has no
	// BYPASSRLS privilege and may read just the Registry.
	sqlx::raw_sql(&format!(
		"CREATE ROLE {role} NOSUPERUSER NOBYPASSRLS; GRANT SELECT ON public.registry TO {role};"
	))
	.execute(&pool)
	.await
	.unwrap();
	let entries = aidash_application::registry::system::pinned_declarations(
		&aidash_server::bootstrap::registry_validation(),
		"aidash://local",
	)
	.unwrap()
	.collect::<Vec<_>>();
	for (operation, name) in [
		("playbook_search", "0121_playbook_tools"),
		("playbook_draft", "0123_playbook_draft_tool"),
		("event_emit", "0124_event_emit_tools"),
		("queue_wave_read", "0126_queue_wave_read"),
		("memory_amend", "0129_internal_preinstalled_tools"),
		("queue_resume", "0129_queue_resume_tool"),
		("collection_create", "0130_collection_tools"),
		("collection_rule_set", "0130_collection_tools"),
		("record_query", "0130_collection_tools"),
		("record_write", "0130_collection_tools"),
		("taint_confirm", "0133_conductor_decision_tools"),
		("taint_waive", "0133_conductor_decision_tools"),
		("pilot_decide", "0133_conductor_decision_tools"),
		("request_reply", "0134_request_reply"),
	] {
		let entry = entries
			.iter()
			.find(|entry| entry.kind == "tool" && entry.config["operation"] == operation)
			.unwrap();
		let mut tx = aidash_server::database::scope::begin_fixture_deployment(&pool)
			.await
			.unwrap();
		sqlx::query(
			"INSERT INTO registry (tenant,id,version,kind,metadata) VALUES ($1,$2,$3,'tool',$4)",
		)
		.bind(tenant)
		.bind(&entry.id)
		.bind(&entry.version)
		.bind(serde_json::to_value(entry).unwrap())
		.execute(&mut *tx)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		let mut tx = pool.begin().await.unwrap();
		sqlx::query(&format!("SET LOCAL ROLE {role}"))
			.execute(&mut *tx)
			.await
			.unwrap();
		let sql = std::fs::read_to_string(
			PathBuf::from(env!("CARGO_MANIFEST_DIR"))
				.join(format!("migrations/registry/sql/backward/{name}.sql")),
		)
		.unwrap();
		let error = sqlx::raw_sql(&sql).execute(&mut *tx).await.unwrap_err();
		assert_eq!(
			error.as_database_error().unwrap().code().as_deref(),
			Some("55000"),
			"{error}"
		);
		assert!(error.to_string().contains(name), "{error}");
		tx.rollback().await.unwrap();
	}
}

/// Adaptive Task Layer storage (#1578, ADR 0210) adds the seven nullable
/// fields and query indexes on `execution_task_layers`, keeps pre-upgrade rows
/// intact with `NULL` values for the new columns, matches the registered
/// `TaskLayer` ORM model state, and reverses cleanly.
#[rstest]
#[tokio::test]
async fn task_layer_storage_migration_preserves_rows_and_roundtrips_columns_and_indexes(
	#[future] fresh_database: MigrationFixture,
) {
	const TABLE: &str = "execution_task_layers";
	use reinhardt::db::migrations::ProjectState;

	// Arrange: migrate just before 0297_task_layer_storage and seed an
	// existing TaskLayer row without the new columns.
	let fixture = fresh_database.await;
	fixture
		.migrate_excluding(&[("execution", "0297_task_layer_storage")])
		.await;
	let tenant = "layer-storage";
	fixture.tenant_root(tenant).await;
	let space = fixture.scratch_space(tenant).await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let base_id = Uuid::new_v4();
	let legacy_layer_id = Uuid::new_v4();
	let legacy_task_id = Uuid::new_v4();
	let legacy_storage_bytes = 21_474_836_480_i64;
	{
		let mut tx = aidash_server::database::scope::begin_fixture_deployment(&pool)
			.await
			.unwrap();
		let base = Query::insert()
			.into_table(Alias::new("execution_space_base_versions"))
			.columns(
				[
					"id",
					"tenant",
					"scratch_space_id",
					"digest",
					"manifest_bytes",
					"is_current",
					"created_at",
				]
				.map(Alias::new),
			)
			.values_panic::<_, reinhardt::query::Value>([
				base_id.into(),
				tenant.into(),
				space.into(),
				format!("sha256:{}", "ab".repeat(32)).into(),
				0_i64.into(),
				true.into(),
				chrono::Utc::now().into(),
			])
			.to_string(PostgresQueryBuilder);
		let layer = Query::insert()
			.into_table(Alias::new("execution_task_layers"))
			.columns(
				[
					"id",
					"tenant",
					"scratch_space_id",
					"task_id",
					"task_generation",
					"base_version_id",
					"storage_bytes",
					"last_active_at",
				]
				.map(Alias::new),
			)
			.values_panic::<_, reinhardt::query::Value>([
				legacy_layer_id.into(),
				tenant.into(),
				space.into(),
				legacy_task_id.into(),
				1_i64.into(),
				base_id.into(),
				legacy_storage_bytes.into(),
				chrono::Utc::now().into(),
			])
			.to_string(PostgresQueryBuilder);
		for statement in [base, layer] {
			sqlx::query(&statement).execute(&mut *tx).await.unwrap();
		}
		tx.commit().await.unwrap();
	}

	// Act: upgrade to head (applying 0297_task_layer_storage).
	fixture.migrate().await;

	// Assert: the migration-built logical state matches the registered TaskLayer
	// ORM model schema, and query indexes exist for history_key and storage_pool.
	let source = FilesystemSource::new(fixture.directory.path().join("migrations"));
	let all_migrations = source.all_migrations().await.unwrap();
	let logical = build_state_from_files(&source).await.unwrap();
	let registered = ProjectState::from_global_registry();
	let columns = |model: &reinhardt::db::migrations::ModelState| {
		model
			.fields
			.iter()
			.map(|(name, field)| {
				(
					name.clone(),
					reinhardt::db::migrations::ColumnDefinition::from_field_state(name, field),
				)
			})
			.collect::<BTreeMap<_, _>>()
	};
	assert_eq!(
		columns(logical.find_model_by_table(TABLE).unwrap()),
		columns(registered.find_model_by_table(TABLE).unwrap()),
		"generated logical migration state must match the registered TaskLayer schema"
	);
	let index_query = Query::select()
		.column("indexdef")
		.from(("pg_catalog", "pg_indexes"))
		.and_where(Expr::col("schemaname").eq("public"))
		.and_where(Expr::col("tablename").eq(TABLE))
		.to_string(PostgresQueryBuilder);
	let indexes: Vec<String> = sqlx::query_scalar(&index_query)
		.fetch_all(&pool)
		.await
		.unwrap();
	assert!(
		indexes
			.iter()
			.any(|def| def.contains("(history_key)") && !def.starts_with("CREATE UNIQUE")),
		"expected non-unique query index on history_key: {indexes:?}"
	);
	assert!(
		indexes
			.iter()
			.any(|def| def.contains("(storage_pool)") && !def.starts_with("CREATE UNIQUE")),
		"expected non-unique query index on storage_pool: {indexes:?}"
	);

	let expected = [
		"history_key",
		"pending_bytes",
		"restore_bytes",
		"storage_ceiling_bytes",
		"storage_history",
		"storage_pool",
		"storage_state",
	];
	// The old allocation must survive with all seven adaptive fields unset.
	{
		let mut tx = aidash_server::database::scope::begin_fixture_deployment(&pool)
			.await
			.unwrap();
		let mut legacy = Query::select();
		legacy
			.column("storage_bytes")
			.from(TABLE)
			.and_where(Expr::col("id").eq(Expr::value(legacy_layer_id)));
		for field in expected {
			legacy.and_where(Expr::col(field).is_null());
		}
		let kept: i64 = sqlx::query_scalar(&legacy.to_string(PostgresQueryBuilder))
			.fetch_one(&mut *tx)
			.await
			.unwrap();
		assert_eq!(kept, legacy_storage_bytes);
		tx.rollback().await.unwrap();
	}
	// Act: roll back 0297_task_layer_storage and verify the new columns and
	// indexes are removed without losing the pre-existing TaskLayer row, then
	// reapply to confirm full round-trip idempotency.
	let migration = source
		.get_migration("execution", "0297_task_layer_storage")
		.await
		.unwrap();
	let mut executor = DatabaseMigrationExecutor::new(fixture.connection.clone())
		.with_migration_history(all_migrations);
	executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap();

	let column_query = Query::select()
		.expr(Expr::col("column_name").cast_as(Alias::new("text")))
		.from(("information_schema", "columns"))
		.and_where(Expr::col("table_schema").eq("public"))
		.and_where(Expr::col("table_name").eq(TABLE))
		.and_where(Expr::col("column_name").is_in(expected))
		.order_by("column_name", reinhardt::query::Order::Asc)
		.to_string(PostgresQueryBuilder);
	let remaining_columns: Vec<String> = sqlx::query_scalar(&column_query)
		.fetch_all(&pool)
		.await
		.unwrap();
	assert!(
		remaining_columns.is_empty(),
		"rollback must drop all seven columns: {remaining_columns:?}"
	);
	let remaining_indexes: Vec<String> = sqlx::query_scalar(&index_query)
		.fetch_all(&pool)
		.await
		.unwrap();
	assert!(
		remaining_indexes
			.iter()
			.all(|definition| !definition.contains("history_key")
				&& !definition.contains("storage_pool")),
		"rollback must drop storage_pool and history_key indexes: {remaining_indexes:?}"
	);
	{
		let mut tx = aidash_server::database::scope::begin_fixture_deployment(&pool)
			.await
			.unwrap();
		let lookup = Query::select()
			.column("storage_bytes")
			.from(TABLE)
			.and_where(Expr::col("id").eq(Expr::value(legacy_layer_id)))
			.to_string(PostgresQueryBuilder);
		let kept_bytes: i64 = sqlx::query_scalar(&lookup)
			.fetch_one(&mut *tx)
			.await
			.unwrap();
		assert_eq!(kept_bytes, legacy_storage_bytes);
		tx.rollback().await.unwrap();
	}

	executor.apply_migrations(&[migration]).await.unwrap();
	let restored_columns: Vec<String> = sqlx::query_scalar(&column_query)
		.fetch_all(&pool)
		.await
		.unwrap();
	assert_eq!(restored_columns, expected);
}

/// Populated two-Tenant upgrade and rollback through `0139` and `0140`: keeps
/// historical `duty_events`, migrates Watcher and completion `duty_pending_events`
/// rows into ordered `pending` rows, drops `duty_pending_events`, and restores
/// it with its policy and pending rows on rollback (#1656).
#[rstest]
#[tokio::test]
async fn durable_event_intake_migrates_populated_pending_and_reverses(
	#[future] fresh_database: MigrationFixture,
) {
	use reinhardt::db::orm::{QueryRow, execution::convert_values};
	use reinhardt::query::IntoValue;

	let fixture = fresh_database.await;
	fixture
		.migrate_excluding(&[
			("workspaces", "0139_durable_event_intake"),
			("workspaces", "0140_durable_event_intake_checks"),
		])
		.await;
	let fixture_pool =
		aidash_server::database::scope::test_fixture_driver(fixture.url.parse().unwrap(), 4);
	let scoped_connection =
		aidash_server::database::native::Pool::from(fixture_pool.clone()).connection();

	struct SeededTenant {
		tenant: &'static str,
		target_duty: Uuid,
		webhook_trigger: Uuid,
		completed_trigger: Uuid,
		legacy_id: Uuid,
		watcher_pending_id: Uuid,
		completion_pending_id: Uuid,
		watcher_at: chrono::DateTime<chrono::Utc>,
		completion_at: chrono::DateTime<chrono::Utc>,
	}

	let base = chrono::Utc::now();
	let mut seeded = Vec::new();
	for (offset_secs, tenant) in [(0_i64, "intake-a"), (1_i64, "intake-b")] {
		fixture.tenant_root(tenant).await;
		let scratch = fixture.scratch_space(tenant).await;
		let node = aidash_domain::nodes::NodeName::derived(tenant).to_string();
		let now = base + chrono::TimeDelta::seconds(offset_secs * 20);
		let thread_id = Uuid::now_v7();
		let source_duty = Uuid::now_v7();
		let target_duty = Uuid::now_v7();
		let webhook_trigger = Uuid::now_v7();
		let completed_trigger = Uuid::now_v7();
		let legacy_id = Uuid::now_v7();
		let watcher_pending_id = Uuid::now_v7();
		let completion_pending_id = Uuid::now_v7();
		let legacy_at = now - chrono::TimeDelta::seconds(10);
		let watcher_at = now - chrono::TimeDelta::seconds(5);
		let completion_at = now - chrono::TimeDelta::seconds(2);

		let mut thread_tx = aidash_server::database::native::Pool::from(fixture_pool.clone())
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
		aidash_server::database::lock_order::execute_fresh_row(
			&mut *thread_tx,
			aidash_server::database::lock_order::LockResource::Threads,
			aidash_server::database::lock_order::LockKey::Uuid(thread_id),
			None,
			|insert| {
				insert
					.columns(
						[
							"id",
							"tenant",
							"node",
							"scratch_space_id",
							"title",
							"created_by",
							"created_at",
							"revision",
						]
						.map(Alias::new),
					)
					.from_subquery(
						Query::select()
							.expr(Expr::value(thread_id))
							.expr(Expr::value(tenant))
							.expr(Expr::value(node.as_str()))
							.expr(Expr::value(scratch))
							.expr(Expr::value("Duty thread"))
							.expr(Expr::value("alice"))
							.expr(Expr::value(now))
							.expr(Expr::value(0_i64))
							.to_owned(),
					);
			},
		)
		.await
		.unwrap();
		thread_tx.commit().await.unwrap();
		let mut tx = scoped_connection.begin().await.unwrap();

		for (duty_id, name) in [(source_duty, "Source"), (target_duty, "Target")] {
			let (sql, args) = Query::insert()
				.into_table(Alias::new("duties"))
				.columns(
					[
						"id",
						"tenant",
						"thread_id",
						"origin_thread_id",
						"requester",
						"credential_id",
						"title",
						"mission",
						"procedure",
						"agent_id",
						"agent_version",
						"max_lateness_seconds",
						"pause_after_failures",
						"anchor",
						"consecutive_failures",
						"revision",
						"created_at",
						"updated_at",
					]
					.map(Alias::new),
				)
				.values_panic([
					IntoValue::into_value(duty_id),
					IntoValue::into_value(tenant),
					IntoValue::into_value(thread_id),
					IntoValue::into_value(Some(thread_id)),
					IntoValue::into_value("alice"),
					IntoValue::into_value(Uuid::now_v7()),
					IntoValue::into_value(name),
					IntoValue::into_value("Do work"),
					IntoValue::into_value(""),
					IntoValue::into_value(Some("reporter")),
					IntoValue::into_value(Some("1.0.0")),
					IntoValue::into_value(3600_i64),
					IntoValue::into_value(3_i32),
					IntoValue::into_value(now),
					IntoValue::into_value(0_i32),
					IntoValue::into_value(0_i64),
					IntoValue::into_value(now),
					IntoValue::into_value(now),
				])
				.build(PostgresQueryBuilder);
			tx.execute(&sql, convert_values(args)).await.unwrap();
		}

		for (trig_id, kind, source_id) in [
			(webhook_trigger, "webhook", None),
			(completed_trigger, "duty_completed", Some(source_duty)),
		] {
			let (sql, args) = Query::insert()
				.into_table(Alias::new("duty_triggers"))
				.columns(
					[
						"id",
						"tenant",
						"thread_id",
						"duty_id",
						"kind",
						"source_duty_id",
						"created_at",
						"created_by",
					]
					.map(Alias::new),
				)
				.values_panic([
					IntoValue::into_value(trig_id),
					IntoValue::into_value(tenant),
					IntoValue::into_value(thread_id),
					IntoValue::into_value(target_duty),
					IntoValue::into_value(kind),
					IntoValue::into_value(source_id),
					IntoValue::into_value(now),
					IntoValue::into_value("alice"),
				])
				.build(PostgresQueryBuilder);
			tx.execute(&sql, convert_values(args)).await.unwrap();
		}

		let (sql, args) = Query::insert()
			.into_table(Alias::new("duty_events"))
			.columns(
				[
					"id",
					"tenant",
					"thread_id",
					"duty_id",
					"trigger_id",
					"received_at",
					"payload",
					"outcome",
				]
				.map(Alias::new),
			)
			.values_panic([
				IntoValue::into_value(legacy_id),
				IntoValue::into_value(tenant),
				IntoValue::into_value(thread_id),
				IntoValue::into_value(target_duty),
				IntoValue::into_value(webhook_trigger),
				IntoValue::into_value(legacy_at),
				IntoValue::into_value(json!({"legacy": true})),
				IntoValue::into_value("started"),
			])
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(args)).await.unwrap();

		for (ev_id, trig_id, received_at, payload) in [
			(watcher_pending_id, None, watcher_at, json!({"watch": 1})),
			(
				completion_pending_id,
				Some(completed_trigger),
				completion_at,
				json!({"done": 1}),
			),
		] {
			let (sql, args) = Query::insert()
				.into_table(Alias::new("duty_pending_events"))
				.columns(
					[
						"id",
						"tenant",
						"duty_id",
						"trigger_id",
						"received_at",
						"payload",
					]
					.map(Alias::new),
				)
				.values_panic([
					IntoValue::into_value(ev_id),
					IntoValue::into_value(tenant),
					IntoValue::into_value(target_duty),
					IntoValue::into_value(trig_id),
					IntoValue::into_value(received_at),
					IntoValue::into_value(payload),
				])
				.build(PostgresQueryBuilder);
			tx.execute(&sql, convert_values(args)).await.unwrap();
		}
		tx.commit().await.unwrap();

		seeded.push(SeededTenant {
			tenant,
			target_duty,
			webhook_trigger,
			completed_trigger,
			legacy_id,
			watcher_pending_id,
			completion_pending_id,
			watcher_at,
			completion_at,
		});
	}

	// Upgrade through 0139 + 0140 and verify per-Tenant rows, sources, JSON, and chronology under Deployment Scope.
	fixture.migrate_excluding(&[]).await;
	let mut tx = scoped_connection.begin().await.unwrap();
	let mut prev_seq = 0_i64;
	for s in &seeded {
		let (sql, args) = Query::select()
			.columns(["id", "trigger_id", "seq", "source", "outcome", "payload"].map(Alias::new))
			.from(Alias::new("duty_events"))
			.and_where(Expr::col("tenant").eq(s.tenant))
			.order_by(Alias::new("seq"), reinhardt::query::Order::Asc)
			.build(PostgresQueryBuilder);
		let rows: Vec<_> = tx
			.fetch_all(&sql, convert_values(args))
			.await
			.unwrap()
			.into_iter()
			.map(QueryRow::from_backend_row)
			.collect();
		assert_eq!(rows.len(), 3, "expected 3 events for {}", s.tenant);
		let seq0 = rows[0].get::<i64>("seq").unwrap();
		let seq1 = rows[1].get::<i64>("seq").unwrap();
		let seq2 = rows[2].get::<i64>("seq").unwrap();
		assert!(prev_seq < seq0 && seq0 < seq1 && seq1 < seq2);
		prev_seq = seq2;

		assert_eq!(rows[0].get::<Uuid>("id").unwrap(), s.legacy_id);
		assert_eq!(
			rows[0].get::<Uuid>("trigger_id").unwrap(),
			s.webhook_trigger
		);
		assert_eq!(rows[0].get::<String>("outcome").unwrap(), "started");
		assert_eq!(rows[0].data["payload"], json!({"legacy": true}));

		assert_eq!(rows[1].get::<Uuid>("id").unwrap(), s.watcher_pending_id);
		assert_eq!(rows[1].get::<Uuid>("trigger_id").unwrap(), s.target_duty);
		assert_eq!(rows[1].get::<String>("source").unwrap(), "watcher");
		assert_eq!(rows[1].get::<String>("outcome").unwrap(), "pending");
		assert_eq!(rows[1].data["payload"], json!({"watch": 1}));

		assert_eq!(rows[2].get::<Uuid>("id").unwrap(), s.completion_pending_id);
		assert_eq!(
			rows[2].get::<Uuid>("trigger_id").unwrap(),
			s.completed_trigger
		);
		assert_eq!(rows[2].get::<String>("source").unwrap(), "duty_completed");
		assert_eq!(rows[2].get::<String>("outcome").unwrap(), "pending");
		assert_eq!(rows[2].data["payload"], json!({"done": 1}));
	}
	tx.commit().await.unwrap();

	// rollback_migrations iterates `migrations.iter().rev()`, so &[m0139, m0140] reverses 0140 then 0139.
	let source =
		FilesystemSource::new(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"));
	let mut executor =
		reinhardt::db::migrations::DatabaseMigrationExecutor::new(fixture.connection.clone());
	let m0139 = source
		.get_migration("workspaces", "0139_durable_event_intake")
		.await
		.unwrap();
	let m0140 = source
		.get_migration("workspaces", "0140_durable_event_intake_checks")
		.await
		.unwrap();
	executor.rollback_migrations(&[m0139, m0140]).await.unwrap();

	let mut tx = scoped_connection.begin().await.unwrap();
	for s in &seeded {
		let (pending_sql, pending_args) = Query::select()
			.columns(["id", "duty_id", "trigger_id", "received_at", "payload"].map(Alias::new))
			.from(Alias::new("duty_pending_events"))
			.and_where(Expr::col("tenant").eq(s.tenant))
			.order_by(Alias::new("received_at"), reinhardt::query::Order::Asc)
			.build(PostgresQueryBuilder);
		let pending_rows: Vec<_> = tx
			.fetch_all(&pending_sql, convert_values(pending_args))
			.await
			.unwrap()
			.into_iter()
			.map(QueryRow::from_backend_row)
			.collect();
		assert_eq!(pending_rows.len(), 2, "restored pending for {}", s.tenant);
		assert_eq!(
			pending_rows[0].get::<Uuid>("id").unwrap(),
			s.watcher_pending_id
		);
		assert_eq!(
			pending_rows[0].get::<Uuid>("duty_id").unwrap(),
			s.target_duty
		);
		assert!(pending_rows[0].data["trigger_id"].is_null());
		assert_eq!(pending_rows[0].data["payload"], json!({"watch": 1}));
		let restored_watcher_at: chrono::DateTime<chrono::Utc> =
			pending_rows[0].get("received_at").unwrap();
		assert_eq!(
			restored_watcher_at.timestamp_micros(),
			s.watcher_at.timestamp_micros()
		);

		assert_eq!(
			pending_rows[1].get::<Uuid>("id").unwrap(),
			s.completion_pending_id
		);
		assert_eq!(
			pending_rows[1].get::<Uuid>("duty_id").unwrap(),
			s.target_duty
		);
		assert_eq!(
			pending_rows[1].get::<Uuid>("trigger_id").unwrap(),
			s.completed_trigger
		);
		assert_eq!(pending_rows[1].data["payload"], json!({"done": 1}));
		let restored_completion_at: chrono::DateTime<chrono::Utc> =
			pending_rows[1].get("received_at").unwrap();
		assert_eq!(
			restored_completion_at.timestamp_micros(),
			s.completion_at.timestamp_micros()
		);

		let (hist_sql, hist_args) = Query::select()
			.columns(["id", "outcome", "payload"].map(Alias::new))
			.from(Alias::new("duty_events"))
			.and_where(Expr::col("tenant").eq(s.tenant))
			.build(PostgresQueryBuilder);
		let hist_rows: Vec<_> = tx
			.fetch_all(&hist_sql, convert_values(hist_args))
			.await
			.unwrap()
			.into_iter()
			.map(QueryRow::from_backend_row)
			.collect();
		assert_eq!(hist_rows.len(), 1);
		assert_eq!(hist_rows[0].get::<Uuid>("id").unwrap(), s.legacy_id);
		assert_eq!(hist_rows[0].get::<String>("outcome").unwrap(), "started");
		assert_eq!(hist_rows[0].data["payload"], json!({"legacy": true}));
	}

	// Verify restored forced RLS and tenant_isolation policy on duty_pending_events.
	let (rls_sql, rls_args) = Query::select()
		.columns(["relrowsecurity", "relforcerowsecurity"].map(Alias::new))
		.from(Alias::new("pg_class"))
		.and_where(Expr::col("relname").eq("duty_pending_events"))
		.build(PostgresQueryBuilder);
	let rls = QueryRow::from_backend_row(
		tx.fetch_one(&rls_sql, convert_values(rls_args))
			.await
			.unwrap(),
	)
	.data;
	assert_eq!(rls["relrowsecurity"], json!(true));
	assert_eq!(rls["relforcerowsecurity"], json!(true));

	let (pol_sql, pol_args) = Query::select()
		.column(Alias::new("policyname"))
		.from(Alias::new("pg_policies"))
		.and_where(Expr::col("tablename").eq("duty_pending_events"))
		.and_where(Expr::col("policyname").eq("tenant_isolation"))
		.build(PostgresQueryBuilder);
	let pol = tx
		.fetch_all(&pol_sql, convert_values(pol_args))
		.await
		.unwrap();
	assert_eq!(pol.len(), 1, "tenant_isolation policy must be restored");
	tx.commit().await.unwrap();
	fixture_pool.close().await;
}

#[rstest]
#[tokio::test]
async fn journal_lifecycle_migrates_existing_events_and_enforces_monotonicity(
	#[future] fresh_database: MigrationFixture,
) {
	let fixture = fresh_database.await;
	fixture
		.migrate_excluding(&[("execution", "0303_context_journals")])
		.await;
	let tenant = "journal-upgrade";
	fixture.tenant_root(tenant).await;
	let node = aidash_domain::nodes::NodeName::derived(tenant).to_string();
	let scratch = fixture.scratch_space(tenant).await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let thread = Uuid::new_v4();
	{
		let mut tx = aidash_server::database::native::Pool::from(pool.clone())
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
		aidash_server::database::lock_order::execute_fresh_row(
			&mut *tx,
			aidash_server::database::lock_order::LockResource::Threads,
			aidash_server::database::lock_order::LockKey::Uuid(thread),
			None,
			|insert| {
				insert
					.columns(
						[
							"id",
							"tenant",
							"node",
							"title",
							"revision",
							"scratch_space_id",
							"created_by",
						]
						.map(reinhardt::query::Alias::new),
					)
					.values_panic([
						reinhardt::query::Expr::value(thread),
						reinhardt::query::Expr::value(tenant),
						reinhardt::query::Expr::value(node.as_str()),
						reinhardt::query::Expr::value("Journal"),
						reinhardt::query::Expr::value(0_i64),
						reinhardt::query::Expr::value(scratch),
						reinhardt::query::Expr::value("alice"),
					]);
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}
	let run = Uuid::new_v4();
	let task = Uuid::new_v4();
	{
		let mut tx = aidash_server::database::native::Pool::from(pool.clone())
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
		aidash_server::database::lock_order::execute_fresh_row(
			&mut *tx,
			aidash_server::database::lock_order::LockResource::Tasks,
			aidash_server::database::lock_order::LockKey::Uuid(task),
			None,
			|insert| {
				insert
					.columns(
						[
							"id",
							"tenant",
							"thread_id",
							"title",
							"description",
							"status",
							"revision",
							"created_by",
						]
						.map(reinhardt::query::Alias::new),
					)
					.values_panic([
						reinhardt::query::Expr::value(task),
						reinhardt::query::Expr::value(tenant),
						reinhardt::query::Expr::value(thread),
						reinhardt::query::Expr::value("Finished"),
						reinhardt::query::Expr::value("Journal"),
						reinhardt::query::Expr::value("COMPLETED"),
						reinhardt::query::Expr::value(1_i64),
						reinhardt::query::Expr::value("alice"),
					]);
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}
	{
		let mut tx = aidash_server::database::native::Pool::from(pool.clone())
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
		aidash_server::database::lock_order::execute_fresh_row(
			&mut *tx,
			aidash_server::database::lock_order::LockResource::TaskExecutions,
			aidash_server::database::lock_order::LockKey::Uuid(run),
			None,
			|insert| {
				insert
					.columns(
						[
							"id",
							"tenant",
							"task_id",
							"thread_id",
							"node",
							"home_node",
							"agent_id",
							"agent_version",
							"phase",
							"pending",
							"revision",
						]
						.map(reinhardt::query::Alias::new),
					)
					.values_panic([
						reinhardt::query::Expr::value(run),
						reinhardt::query::Expr::value(tenant),
						reinhardt::query::Expr::value(task),
						reinhardt::query::Expr::value(thread),
						reinhardt::query::Expr::value(node.as_str()),
						reinhardt::query::Expr::value(format!("aidash://migration/{node}")),
						reinhardt::query::Expr::value("fixture"),
						reinhardt::query::Expr::value("1.0.0"),
						reinhardt::query::Expr::value("CANCELLED"),
						reinhardt::query::Expr::value(json!({"data":{},"state_version":1})),
						reinhardt::query::Expr::value(1_i64),
					]);
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}
	sqlx::query("INSERT INTO run_context_events (run_id,tenant,seq,origin,event,digest) VALUES ($1,$2,4294967296,'appended','{}','fixture')")
		.bind(run).bind(tenant).execute(&pool).await.unwrap();
	fixture.migrate().await;
	let metadata: (String, String, i64) = sqlx::query_as(
		"SELECT journal_state,extraction_outcome,last_seq FROM run_context_journals WHERE run_id=$1",
	)
	.bind(run)
	.fetch_one(&pool)
	.await
	.unwrap();
	assert_eq!(
		metadata,
		("Closed".into(), "not_applicable".into(), 4294967296)
	);
	let forced: bool = sqlx::query_scalar("SELECT relrowsecurity AND relforcerowsecurity FROM pg_class WHERE oid='run_context_journals'::regclass").fetch_one(&pool).await.unwrap();
	assert!(forced);
	sqlx::query("DELETE FROM run_context_events WHERE run_id=$1")
		.bind(run)
		.execute(&pool)
		.await
		.unwrap();
	assert!(
		sqlx::query("UPDATE run_context_journals SET last_seq=0 WHERE run_id=$1")
			.bind(run)
			.execute(&pool)
			.await
			.unwrap_err()
			.to_string()
			.contains("Invalid Context Journal transition")
	);
	for state in ["Archived", "Expired", "Erased"] {
		assert_eq!(
			sqlx::query("UPDATE run_context_journals SET journal_state=$2 WHERE run_id=$1")
				.bind(run)
				.bind(state)
				.execute(&pool)
				.await
				.unwrap()
				.rows_affected(),
			1
		);
		assert!(
			sqlx::query("UPDATE run_context_journals SET journal_state='Active' WHERE run_id=$1")
				.bind(run)
				.execute(&pool)
				.await
				.unwrap_err()
				.to_string()
				.contains("Invalid Context Journal transition")
		);
	}
}

/// Deployment fencing covers both kinds of pending owner. Check the actual
/// reverse DDL, including what it sees without an active Tenant scope.
#[rstest]
#[case::contended(false)]
#[case::awaiting_pod_start(true)]
#[tokio::test]
async fn placement_downgrade_requires_drain_and_old_command_submission_is_fenced(
	#[case] starting: bool,
	#[future] fresh_database: MigrationFixture,
) {
	use aidash_domain::run_state::{PlacementWait, RecoveryState, RunState, encode};
	use aidash_server::database::scope::begin_fixture_deployment;
	let fixture = fresh_database.await;
	fixture.migrate().await;
	let tenant = "placement";
	fixture.tenant_root(tenant).await;
	let space = fixture.scratch_space(tenant).await;
	let node = aidash_domain::nodes::NodeName::derived(tenant).to_string();
	let thread = Uuid::new_v4();
	let run = Uuid::new_v4();
	let task = Uuid::new_v4();
	let command = Uuid::new_v4();
	let wait = PlacementWait::blocked(
		None,
		format!("{command}:1"),
		space,
		Uuid::new_v4(),
		chrono::Utc::now(),
	);
	let state = RunState::ToolCall(Box::default());
	let pending = encode(
		&state,
		&RecoveryState {
			placement: Some(PlacementWait {
				operation: run.to_string(),
				ticket: Uuid::new_v4(),
				..wait.clone()
			}),
			..Default::default()
		},
	)
	.unwrap();
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let mut tx = aidash_server::database::native::Pool::from(pool.clone())
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	aidash_server::database::lock_order::execute_fresh_row(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::Threads,
		aidash_server::database::lock_order::LockKey::Uuid(thread),
		None,
		|insert| {
			insert
				.columns([
					"id",
					"tenant",
					"node",
					"title",
					"revision",
					"scratch_space_id",
					"created_by",
				])
				.values_panic([
					Expr::value(thread),
					Expr::value(tenant),
					Expr::value(node.clone()),
					Expr::value("Placement"),
					Expr::value(0_i64),
					Expr::value(space),
					Expr::value("alice"),
				]);
		},
	)
	.await
	.unwrap();
	aidash_server::database::lock_order::execute_fresh_row(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::Tasks,
		aidash_server::database::lock_order::LockKey::Uuid(task),
		None,
		|insert| {
			insert
				.columns([
					"id",
					"tenant",
					"thread_id",
					"title",
					"description",
					"status",
					"owner",
					"revision",
					"created_by",
				])
				.values_panic([
					Expr::value(task),
					Expr::value(tenant),
					Expr::value(thread),
					Expr::value("Placement"),
					Expr::value("Resume"),
					Expr::value("RUNNING"),
					Expr::value("agent"),
					Expr::value(1_i64),
					Expr::value("alice"),
				]);
		},
	)
	.await
	.unwrap();
	aidash_server::database::lock_order::execute_fresh_row(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		aidash_server::database::lock_order::LockKey::Uuid(run),
		None,
		|insert| {
			insert
				.columns([
					"id",
					"tenant",
					"task_id",
					"thread_id",
					"node",
					"home_node",
					"agent_id",
					"agent_version",
					"phase",
					"control",
					"pending",
				])
				.values_panic([
					Expr::value(run),
					Expr::value(tenant),
					Expr::value(task),
					Expr::value(thread),
					Expr::value(node.clone()),
					Expr::value(format!("aidash://migration/{node}")),
					Expr::value("agent"),
					Expr::value("1"),
					Expr::value("TOOL_CALL"),
					Expr::value("ACTIVE"),
					Expr::value(pending),
				]);
		},
	)
	.await
	.unwrap();
	let op_sql = Query::insert()
		.into_table("core_operations")
		.columns([
			"id",
			"area_id",
			"run_id",
			"credential_id",
			"tenant",
			"principal",
			"request_key",
			"digest",
			"kind",
			"state",
			"epoch",
			"generation",
			"revision",
			"policy_revision",
			"subjects",
			"input",
			"result",
		])
		.values_panic([
			Expr::value(command),
			Expr::value(Uuid::new_v4()),
			Expr::value(run),
			Expr::value(Uuid::new_v4()),
			Expr::value(tenant),
			Expr::value("agent"),
			Expr::value(command.to_string()),
			Expr::value("fixture"),
			Expr::value("shell"),
			Expr::value("prepared"),
			Expr::value(1_i64),
			Expr::value(1_i64),
			Expr::value(1_i64),
			Expr::value(1_i64),
			Expr::value(json!([])),
			Expr::value(json!({"runtime":"pod","scratch_space_id":space})),
			Expr::value(if starting {
				json!({"waiting_reason":"Task Pod starting","placement_recheck":wait.ticket})
			} else {
				json!({"placement_wait":wait})
			}),
		])
		.to_string(PostgresQueryBuilder);
	tx.execute(&op_sql, vec![]).await.unwrap();
	tx.commit().await.unwrap();
	let mut stale = begin_fixture_deployment(&pool).await.unwrap();
	let submit = Query::update()
		.table("core_operations")
		.value(Alias::new("state"), "submitted")
		.value(Alias::new("result"), json!({"dispatch_pending":true}))
		.and_where(Expr::col("id").eq(Expr::value(command)))
		.to_string(PostgresQueryBuilder);
	let error = sqlx::query(&submit).execute(&mut *stale).await.unwrap_err();
	assert!(error.to_string().contains("placement ticket"), "{error}");
	stale.rollback().await.unwrap();
	let mut stale = begin_fixture_deployment(&pool).await.unwrap();
	let forget = Query::update()
		.table("core_operations")
		.value(
			Alias::new("result"),
			json!({"waiting_reason":"Space Base staging"}),
		)
		.and_where(Expr::col("id").eq(Expr::value(command)))
		.to_string(PostgresQueryBuilder);
	let error = sqlx::query(&forget).execute(&mut *stale).await.unwrap_err();
	assert!(error.to_string().contains("placement ticket"), "{error}");
	stale.rollback().await.unwrap();
	let reverse =
		include_str!("../../../../migrations/execution/sql/backward/0308_placement_wait_fence.sql");
	let drain_pending = encode(&state, &RecoveryState::default()).unwrap();
	let cancel = Query::update()
		.table("core_operations")
		.value(Alias::new("state"), "cancelled")
		.value(Alias::new("result"), json!({"termination_confirmed":true}))
		.and_where(Expr::col("id").eq(Expr::value(command)))
		.to_string(PostgresQueryBuilder);
	for (constraint, is_run_drain) in [
		("execution_drain_placement_waits", true),
		("execution_drain_prepared_placements", false),
	] {
		let mut rollback = pool.begin().await.unwrap();
		let error = sqlx::raw_sql(reverse)
			.execute(&mut *rollback)
			.await
			.unwrap_err();
		assert_eq!(
			error.as_database_error().unwrap().constraint(),
			Some(constraint),
			"{error}"
		);
		rollback.rollback().await.unwrap();
		let mut tx = aidash_server::database::native::Pool::from(pool.clone())
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
		let affected = if is_run_drain {
			aidash_server::database::lock_order::execute_update_for_mode(
				&mut *tx,
				aidash_server::database::lock_order::LockResource::TaskExecutions,
				vec![aidash_server::database::lock_order::LockKey::Uuid(run)],
				aidash_server::database::lock_order::LockMode::NoKeyUpdate,
				true,
				|update| {
					update
						.value(Alias::new("pending"), drain_pending.clone())
						.and_where(Expr::col("id").eq(Expr::value(run)));
				},
			)
			.await
			.unwrap()
		} else {
			tx.execute(&cancel, vec![]).await.unwrap().rows_affected
		};
		assert_eq!(affected, 1);
		tx.commit().await.unwrap();
	}
	let mut rollback = pool.begin().await.unwrap();
	sqlx::raw_sql(reverse)
		.execute(&mut *rollback)
		.await
		.unwrap();
	rollback.rollback().await.unwrap();
}

/// #1847: the lease clocks live workers hold move to `run_leases` with their
/// owners, expired ones included, so a claim still charges the Lease Recovery
/// it owes. Rolling back puts each clock back on its Run.
#[rstest]
#[tokio::test]
async fn run_leases_carry_over_lease_clocks_and_reverse(
	#[future] fresh_database: MigrationFixture,
) {
	let fixture = fresh_database.await;
	fixture
		.migrate_excluding(&[("execution", "0311_run_leases")])
		.await;
	// The copied leases root at their Tenant (run_leases_tenant_fkey).
	fixture.tenant_root("acme").await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	// Postgres keeps microseconds; compare what it can store.
	let now = chrono::SubsecRound::trunc_subsecs(chrono::Utc::now(), 6);
	let rows = [
		Some(now + chrono::Duration::minutes(5)),
		Some(now - chrono::Duration::minutes(5)),
		None,
	]
	.map(|until| (Uuid::new_v4(), until.map(|until| (Uuid::new_v4(), until))));
	// Seed beside the Run triggers, which need a Task and a Thread this
	// history does not otherwise create.
	let mut seed = aidash_server::database::native::Pool::from(pool.clone())
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	seed.execute("SET LOCAL session_replication_role = replica", vec![])
		.await
		.unwrap();
	let mut sorted_rows = rows.to_vec();
	sorted_rows.sort_by_key(|(id, _)| *id);
	for (id, lease) in sorted_rows {
		aidash_server::database::lock_order::execute_fresh_row(
			&mut *seed,
			aidash_server::database::lock_order::LockResource::TaskExecutions,
			aidash_server::database::lock_order::LockKey::Uuid(id),
			None,
			|insert| {
				insert
					.columns(
						[
							"id",
							"tenant",
							"task_id",
							"thread_id",
							"node",
							"home_node",
							"agent_id",
							"agent_version",
							"phase",
							"control",
							"control_source",
							"context",
							"pending",
							"lease_owner",
							"lease_until",
						]
						.map(Alias::new),
					)
					.values_panic::<_, reinhardt::query::Value>([
						id.into(),
						"acme".into(),
						Uuid::new_v4().into(),
						Uuid::new_v4().into(),
						"acme".into(),
						"aidash://migration/acme".into(),
						"agent".into(),
						"1".into(),
						"THINKING".into(),
						"ACTIVE".into(),
						"tenant".into(),
						json!([]).into(),
						json!({}).into(),
						reinhardt::query::Value::Uuid(lease.map(|(owner, _)| Box::new(owner))),
						// An untyped literal; the column casts it to timestamptz.
						reinhardt::query::Value::String(
							lease.map(|(_, until)| Box::new(until.to_rfc3339())),
						),
					]);
			},
		)
		.await
		.unwrap();
	}
	seed.commit().await.unwrap();

	fixture.migrate().await;

	let leases: BTreeMap<Uuid, (Uuid, chrono::DateTime<chrono::Utc>)> =
		sqlx::query_as::<_, (Uuid, Uuid, chrono::DateTime<chrono::Utc>)>(
			"SELECT run_id, owner, until FROM run_leases",
		)
		.fetch_all(&pool)
		.await
		.unwrap()
		.into_iter()
		.map(|(run, owner, until)| (run, (owner, until)))
		.collect();
	let expected: BTreeMap<_, _> = rows
		.iter()
		.filter_map(|&(id, lease)| lease.map(|lease| (id, lease)))
		.collect();
	// Postgres keeps microseconds; compare at that precision.
	let micros = |leases: &BTreeMap<Uuid, (Uuid, chrono::DateTime<chrono::Utc>)>| {
		leases
			.iter()
			.map(|(run, (owner, until))| (*run, *owner, until.timestamp_micros()))
			.collect::<Vec<_>>()
	};
	assert_eq!(micros(&leases), micros(&expected));

	let history =
		FilesystemSource::new(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"))
			.all_migrations()
			.await
			.unwrap();
	let mut executor = DatabaseMigrationExecutor::new(fixture.connection.clone())
		.with_migration_history(history.clone());
	// The Judge request table depends on the wake schedule, so it goes back first.
	executor
		.rollback_migrations(&[migration_in(
			&history,
			"execution",
			"0332_card_judge_requests",
		)])
		.await
		.unwrap();
	executor
		.rollback_migrations(&[migration_in(
			&history,
			"execution",
			"0331_activation_wake_schedule",
		)])
		.await
		.unwrap();
	// Reverse the merge and Card Writer migrations before the trigger locks.
	// The lineage migration depends on the settlement tables, and so do the
	// Checkpoint Trees and the blob fencing, so they go first.
	for (app, name) in [
		("execution", "0330_checkpoint_trees_state"),
		("execution", "0329_checkpoint_trees"),
		("execution", "0328_blob_deletion_fencing"),
		("execution", "0327_conductor_request_ledgers"),
		("execution", "0326_settle_wait_state"),
		("execution", "0325_external_agent_profile_holds_state"),
		("execution", "0324_external_agent_profile_holds"),
		("workspaces", "0157_task_updated_at"),
		("workspaces", "0156_queue_limit_tombstones"),
		("workspaces", "0155_deliverable_lineage_taint"),
		("execution", "0323_task_settlements"),
	] {
		executor
			.rollback_migrations(&[migration_in(&history, app, name)])
			.await
			.unwrap();
	}
	executor
		.rollback_migrations(&[migration_in(
			&history,
			"execution",
			"0322_merge_provider_usage",
		)])
		.await
		.unwrap();
	executor
		.rollback_migrations(&[migration_in(
			&history,
			"execution",
			"0321_merge_context_journals",
		)])
		.await
		.unwrap();
	executor
		.rollback_migrations(&[migration_in(
			&history,
			"execution",
			"0320_merge_ask_delivery",
		)])
		.await
		.unwrap();
	executor
		.rollback_migrations(&[migration_in(
			&history,
			"execution",
			"0319_merge_interventions_and_runner",
		)])
		.await
		.unwrap();
	executor
		.rollback_migrations(&[migration_in(
			&history,
			"execution",
			"0318_merge_runner_and_card_writer",
		)])
		.await
		.unwrap();
	executor
		.rollback_migrations(&[migration_in(
			&history,
			"execution",
			"0317_run_interventions",
		)])
		.await
		.unwrap();
	// 0316 depends on 0315, so it goes back first.
	executor
		.rollback_migrations(&[migration_in(&history, "execution", "0316_card_effects")])
		.await
		.unwrap();
	// 0315 depends on 0314, so it goes back first.
	executor
		.rollback_migrations(&[migration_in(&history, "execution", "0315_trigger_locks")])
		.await
		.unwrap();
	// 0314 depends on 0313, so it goes back first.
	executor
		.rollback_migrations(&[migration_in(&history, "execution", "0314_settle_requests")])
		.await
		.unwrap();
	// 0313 depends on 0312, so it goes back first.
	executor
		.rollback_migrations(&[migration_in(&history, "execution", "0313_card_heads")])
		.await
		.unwrap();
	// 0312 depends on 0311, so it goes back first.
	executor
		.rollback_migrations(&[migration_in(&history, "execution", "0312_run_inbox_heads")])
		.await
		.unwrap();
	executor
		.rollback_migrations(&[migration_in(&history, "execution", "0311_run_leases")])
		.await
		.unwrap();
	for &(id, lease) in &rows {
		let restored: (Option<Uuid>, Option<chrono::DateTime<chrono::Utc>>) =
			sqlx::query_as("SELECT lease_owner, lease_until FROM task_executions WHERE id = $1")
				.bind(id)
				.fetch_one(&pool)
				.await
				.unwrap();
		assert_eq!(
			(restored.0, restored.1.map(|until| until.timestamp_micros())),
			(
				lease.map(|(owner, _)| owner),
				lease.map(|(_, until)| until.timestamp_micros())
			),
		);
	}
}

/// A Run paused or ended before #1848 keeps its reason in `causes`, so a
/// resumed Deployment still finds Runs paused by a Budget, a tenant deletion
/// or an identity check. Rolling back puts the text back in `error`.
#[rstest]
#[tokio::test]
async fn run_causes_carry_over_paused_and_ended_errors_and_reverse(
	#[future] fresh_database: MigrationFixture,
) {
	let fixture = fresh_database.await;
	fixture
		.migrate_excluding(&[("execution", "0310_run_causes")])
		.await;
	fixture.tenant_root("acme").await;
	let node = aidash_domain::nodes::NodeName::derived("acme").to_string();
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let budget = "Egress Budget Hard Limit reached; raise the limit, then resume the Run";
	let rows = [
		("PAUSED", "WAITING", Some(budget)),
		("PAUSED", "READY", Some("tenant deleted")),
		("PAUSED", "READY", Some("identity status unavailable")),
		("ACTIVE", "FAILED", Some("duplicate key value")),
		("CANCELLED", "CANCELLED", Some("tenant deleted")),
		("ACTIVE", "THINKING", Some("provider timed out")),
		("ACTIVE", "READY", Some("execution.queued")),
		("ACTIVE", "COMPLETED", None),
		("ACTIVE", "WAITING", Some("saved failure")),
		(
			"ACTIVE",
			"COMPLETED",
			Some(
				"Tool submit did not record its outcome before the Run moved on and may have partly happened.",
			),
		),
	]
	.map(|(control, phase, error)| (Uuid::new_v4(), control, phase, error));
	// Seed beside the Run triggers, which need a Task and a Thread this
	// history does not otherwise create.
	let mut seed = aidash_server::database::native::Pool::from(pool.clone())
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	seed.execute("SET LOCAL session_replication_role = replica", vec![])
		.await
		.unwrap();
	let mut sorted_rows = rows.to_vec();
	sorted_rows.sort_by_key(|(id, _, _, _)| *id);
	for (id, control, phase, error) in sorted_rows {
		aidash_server::database::lock_order::execute_fresh_row(&mut *seed,
			aidash_server::database::lock_order::LockResource::TaskExecutions,
			aidash_server::database::lock_order::LockKey::Uuid(id)
			,
			None,
			|insert| {
				insert
					.columns(
				[
					"id",
					"tenant",
					"task_id",
					"thread_id",
					"node",
					"home_node",
					"agent_id",
					"agent_version",
					"phase",
					"control",
					"control_source",
					"context",
					"pending",
					"error",
				]
				.map(Alias::new),
			)
			.values_panic::<_, reinhardt::query::Value>([
				id.into(),
				"acme".into(),
				Uuid::new_v4().into(),
				Uuid::new_v4().into(),
				node.clone().into(),
				"aidash://migration/acme".into(),
				"agent".into(),
				"1".into(),
				phase.into(),
				control.into(),
				"tenant".into(),
				json!([]).into(),
				if phase == "WAITING" && control == "ACTIVE" {
					json!({"state_version":1,"data":{"reason":"failure_delivery","target":"FAILED","wake_at":"2030-01-01T00:00:00Z","last_delivery_error":null},"recovery":{}})
				} else {json!({})}.into(),
				reinhardt::query::Value::String(error.map(|text| Box::new(text.to_owned())),
						).into(),
			])
			;
		},
		).await.unwrap();
	}
	for (run, tool, safe) in [
		(rows[9].0, "submit", false),
		(rows[9].0, "read", true),
		(rows[2].0, "publish", false),
	] {
		aidash_server::database::native::query("INSERT INTO invocations (idempotency_key, run_id, tool, input, status, replay_safe, tenant) VALUES ($1, $2, $3, '{}', 'UNRECORDED', $4, 'acme')")
			.bind(format!("{run}:{tool}")).bind(run).bind(tool).bind(safe)
			.execute(&mut *seed).await.unwrap();
	}
	seed.commit().await.unwrap();

	fixture.migrate().await;

	let causes = |id: Uuid| {
		let pool = pool.clone();
		async move {
			let select = Query::select()
				.column(Alias::new("causes"))
				.from(Alias::new("task_executions"))
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)))
				.to_string(PostgresQueryBuilder);
			sqlx::query_scalar::<_, serde_json::Value>(&select)
				.fetch_one(&pool)
				.await
				.unwrap()
		}
	};
	let wait = |kind: &str, detail: &str| json!({"current_wait": {"kind": kind, "detail": detail}});
	let end =
		|kind: &str, detail: &str| json!({"terminal_cause": {"kind": kind, "detail": detail}});
	let expected = [
		wait("budget", budget),
		wait("person", "tenant deleted"),
		json!({"current_wait":{"kind":"identity_status","detail":"identity status unavailable"},
			"unrecorded_calls":[{"tool":"publish","moved_on":true}]}),
		end("harness_failure", "duplicate key value"),
		end("cancelled", "tenant deleted"),
		// A Run that is not paused gets its wait from its next worker.
		json!({}),
		json!({}),
		json!({}),
		json!({"current_wait":{"kind":"delivery","detail":"saved failure"},"terminal_cause":{"kind":"harness_failure","detail":"saved failure"}}),
		json!({"unrecorded_calls":[{"tool":"submit","moved_on":true}]}),
	];
	for ((id, control, phase, _), expected) in rows.iter().zip(expected) {
		assert_eq!(causes(*id).await, expected, "{control} {phase}");
	}

	// Persist the same redacted Activation as the terminal receipt writer.
	use aidash_domain::federation::execution::admission::{
		Activation, REMOTE_WAIT_SENTENCE, RemoteExecutionControlState, RemoteExecutionPhase,
	};
	let id = rows[3].0;
	let grant_id = Uuid::new_v4();
	let activation = Activation {
		grant_id,
		admission_id: id,
		run_id: id,
		phase: RemoteExecutionPhase::Failed,
		control: RemoteExecutionControlState::Active,
		causes: serde_json::from_value::<aidash_domain::run_state::RunCauses>(causes(id).await)
			.unwrap()
			.redact(REMOTE_WAIT_SENTENCE),
		semantic_reason: None,
		context_reason: None,
		summary_exhaustion: None,
		declinable_call: None,
		wait_resolver: None,
		intervention: None,
	};
	let mut seed = pool.begin().await.unwrap();
	sqlx::query("SET LOCAL session_replication_role = replica")
		.execute(&mut *seed)
		.await
		.unwrap();
	sqlx::query("INSERT INTO authorization_remote_terminal_receipts (id,tenant,node,source_node,grant_id,activation) SELECT id,tenant,node,home_node,$2,$3 FROM task_executions WHERE id=$1")
		.bind(id).bind(grant_id).bind(json!(activation)).execute(&mut *seed).await.unwrap();
	seed.commit().await.unwrap();

	let history =
		FilesystemSource::new(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"))
			.all_migrations()
			.await
			.unwrap();
	let mut executor = DatabaseMigrationExecutor::new(fixture.connection.clone())
		.with_migration_history(history.clone());
	// The Judge request table depends on the wake schedule, so it goes back first.
	executor
		.rollback_migrations(&[migration_in(
			&history,
			"execution",
			"0332_card_judge_requests",
		)])
		.await
		.unwrap();
	executor
		.rollback_migrations(&[migration_in(
			&history,
			"execution",
			"0331_activation_wake_schedule",
		)])
		.await
		.unwrap();
	// Reverse the merge and Card Writer migrations before the trigger locks.
	// The lineage migration depends on the settlement tables, and so do the
	// Checkpoint Trees and the blob fencing, so they go first.
	for (app, name) in [
		("execution", "0330_checkpoint_trees_state"),
		("execution", "0329_checkpoint_trees"),
		("execution", "0328_blob_deletion_fencing"),
		("execution", "0327_conductor_request_ledgers"),
		("execution", "0326_settle_wait_state"),
		("execution", "0325_external_agent_profile_holds_state"),
		("execution", "0324_external_agent_profile_holds"),
		("workspaces", "0157_task_updated_at"),
		("workspaces", "0156_queue_limit_tombstones"),
		("workspaces", "0155_deliverable_lineage_taint"),
		("execution", "0323_task_settlements"),
	] {
		executor
			.rollback_migrations(&[migration_in(&history, app, name)])
			.await
			.unwrap();
	}
	executor
		.rollback_migrations(&[migration_in(
			&history,
			"execution",
			"0322_merge_provider_usage",
		)])
		.await
		.unwrap();
	executor
		.rollback_migrations(&[migration_in(
			&history,
			"execution",
			"0321_merge_context_journals",
		)])
		.await
		.unwrap();
	executor
		.rollback_migrations(&[migration_in(
			&history,
			"execution",
			"0320_merge_ask_delivery",
		)])
		.await
		.unwrap();
	executor
		.rollback_migrations(&[migration_in(
			&history,
			"execution",
			"0319_merge_interventions_and_runner",
		)])
		.await
		.unwrap();
	executor
		.rollback_migrations(&[migration_in(
			&history,
			"execution",
			"0318_merge_runner_and_card_writer",
		)])
		.await
		.unwrap();
	executor
		.rollback_migrations(&[migration_in(
			&history,
			"execution",
			"0317_run_interventions",
		)])
		.await
		.unwrap();
	// 0316 depends on 0315, so it goes back first.
	executor
		.rollback_migrations(&[migration_in(&history, "execution", "0316_card_effects")])
		.await
		.unwrap();
	// 0315 depends on 0314, so it goes back first.
	executor
		.rollback_migrations(&[migration_in(&history, "execution", "0315_trigger_locks")])
		.await
		.unwrap();
	// 0314 depends on 0313, so it goes back first.
	executor
		.rollback_migrations(&[migration_in(&history, "execution", "0314_settle_requests")])
		.await
		.unwrap();
	// 0313 depends on 0312, so it goes back first.
	executor
		.rollback_migrations(&[migration_in(&history, "execution", "0313_card_heads")])
		.await
		.unwrap();
	// 0312 depends on 0311, so it goes back first.
	executor
		.rollback_migrations(&[migration_in(&history, "execution", "0312_run_inbox_heads")])
		.await
		.unwrap();
	// 0311 depends on 0310, so it goes back first.
	executor
		.rollback_migrations(&[migration_in(&history, "execution", "0311_run_leases")])
		.await
		.unwrap();
	executor
		.rollback_migrations(&[migration_in(&history, "execution", "0310_run_causes")])
		.await
		.unwrap();
	let receipt: Value = sqlx::query_scalar(
		"SELECT activation FROM authorization_remote_terminal_receipts WHERE id=$1",
	)
	.bind(id)
	.fetch_one(&pool)
	.await
	.unwrap();
	assert_eq!(
		receipt,
		json!({"grant_id":grant_id,"admission_id":id,"run_id":id,
		"phase":"FAILED","control":"ACTIVE","semantic_reason":null,"error":REMOTE_WAIT_SENTENCE})
	);
	// The previous identity recovery predicate and the unsafe call must both survive.
	let warning: String = sqlx::query_scalar(
		"SELECT i.tool FROM task_executions r JOIN invocations i ON (i.tenant, i.run_id) = (r.tenant, r.id)
		 WHERE r.id=$1 AND r.control='PAUSED' AND r.error='identity status unavailable'
		 AND i.status='UNRECORDED' AND NOT i.replay_safe",
	).bind(rows[2].0).fetch_one(&pool).await.unwrap();
	assert_eq!(warning, "publish");
	for &(id, control, phase, error) in rows[..5].iter().chain(&rows[9..]) {
		let select = Query::select()
			.column(Alias::new("error"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder);
		let restored: Option<String> = sqlx::query_scalar(&select).fetch_one(&pool).await.unwrap();
		assert_eq!(restored.as_deref(), error, "{control} {phase}");
	}
}

#[rstest]
#[tokio::test]
async fn populated_upgrade_preserves_checkpoints_and_blocks_unconfirmed_stops(
	#[future] fresh_database: MigrationFixture,
) {
	let fixture = fresh_database.await;
	let mut plan = MigrationPlan::new();
	plan.migrations =
		FilesystemSource::new(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"))
			.all_migrations()
			.await
			.unwrap();
	plan.sort().unwrap();
	let checkpoints = ("execution", "0301_task_layer_state_machines");
	let stops = ("workspaces", "0145_drop_task_plan_node_stops");
	let baseline = history_before(&plan, &[checkpoints, stops]);
	let mut executor = DatabaseMigrationExecutor::new(fixture.connection.clone());
	executor.apply_migrations(&baseline).await.unwrap();
	fixture.tenant_root("acme").await;
	let space = fixture.scratch_space("acme").await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let mut tx = aidash_server::database::native::Pool::from(pool.clone())
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	let node = aidash_domain::nodes::NodeName::derived("acme").to_string();
	let (layer, base, run, task, thread) = (
		Uuid::new_v4(),
		Uuid::new_v4(),
		Uuid::new_v4(),
		Uuid::new_v4(),
		Uuid::new_v4(),
	);
	aidash_server::database::lock_order::execute_fresh_row(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::Threads,
		aidash_server::database::lock_order::LockKey::Uuid(thread),
		None,
		|insert| {
			insert
				.columns([
					"id",
					"tenant",
					"node",
					"title",
					"revision",
					"scratch_space_id",
					"created_by",
				])
				.from_subquery(
					Query::select()
						.expr(Expr::value(thread))
						.expr(Expr::value("acme"))
						.expr(Expr::value(node.as_str()))
						.expr(Expr::value("Upgrade"))
						.expr(Expr::value(1_i64))
						.expr(Expr::value(space))
						.expr(Expr::value("alice"))
						.to_owned(),
				);
		},
	)
	.await
	.unwrap();
	aidash_server::database::lock_order::execute_fresh_row(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::Tasks,
		aidash_server::database::lock_order::LockKey::Uuid(task),
		None,
		|insert| {
			insert
				.columns([
					"id",
					"tenant",
					"thread_id",
					"title",
					"description",
					"status",
					"revision",
					"created_by",
				])
				.from_subquery(
					Query::select()
						.expr(Expr::value(task))
						.expr(Expr::value("acme"))
						.expr(Expr::value(thread))
						.expr(Expr::value("Upgrade"))
						.expr(Expr::value("Fixture"))
						.expr(Expr::value("COMPLETED"))
						.expr(Expr::value(1_i64))
						.expr(Expr::value("alice"))
						.to_owned(),
				);
		},
	)
	.await
	.unwrap();
	aidash_server::database::lock_order::execute_fresh_row(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		aidash_server::database::lock_order::LockKey::Uuid(run),
		None,
		|insert| {
			insert
				.columns([
					"id",
					"tenant",
					"task_id",
					"thread_id",
					"node",
					"home_node",
					"agent_id",
					"agent_version",
					"phase",
					"pending",
					"revision",
				])
				.from_subquery(
					Query::select()
						.expr(Expr::value(run))
						.expr(Expr::value("acme"))
						.expr(Expr::value(task))
						.expr(Expr::value(thread))
						.expr(Expr::value(node.as_str()))
						.expr(Expr::value("aidash://upgrade"))
						.expr(Expr::value("agent"))
						.expr(Expr::value("1.0.0"))
						.expr(Expr::value("COMPLETED"))
						.expr(Expr::value(json!({"data": {}, "state_version": 1})))
						.expr(Expr::value(1_i64))
						.to_owned(),
				);
		},
	)
	.await
	.unwrap();
	aidash_server::database::native::query("INSERT INTO execution_space_base_versions (id,tenant,scratch_space_id,digest,manifest_bytes,is_current,created_at) VALUES ($1,'acme',$2,$3,0,true,now())").bind(base).bind(space).bind(format!("sha256:{}","ab".repeat(32))).execute(&mut *tx).await.unwrap();
	aidash_server::database::native::query("INSERT INTO execution_task_layers (id,tenant,scratch_space_id,task_id,task_generation,base_version_id,storage_bytes,last_active_at) VALUES ($1,'acme',$2,$3,1,$4,21474836480,now())").bind(layer).bind(space).bind(task).bind(base).execute(&mut *tx).await.unwrap();
	// Equal timestamps and reverse insertion order exercise the UUID tie-break.
	for (n, state) in [(4, "network"), (3, "uploaded"), (2, "saved"), (1, "saved")] {
		let id = Uuid::from_u128(n);
		aidash_server::database::native::query("INSERT INTO stints (id,tenant,run_id,agent_id,agent_version,node,started_at,ended_at,end_reason) VALUES ($1,'acme',$2,'agent','1.0.0',$3,now(),now(),'completed')").bind(id).bind(run).bind(&node).execute(&mut *tx).await.unwrap();
		aidash_server::database::native::query("INSERT INTO execution_layer_checkpoints (id,tenant,scratch_space_id,layer_id,pod_id,pod_generation,task_generation,ended_at,retry_at,state,digest) VALUES ($1,'acme',$2,$3,$4,1,1,now(),now(),$5,$6)").bind(id).bind(space).bind(layer).bind(Uuid::new_v4()).bind(state).bind((state!="network").then(||format!("sha256:{n:064x}"))).execute(&mut *tx).await.unwrap();
	}
	aidash_server::database::native::query("INSERT INTO task_plan_node_stops (task_id,tenant,card_id,conductor_run_id,retry_at) VALUES ($1,'acme',$2,$3,now())").bind(task).bind(thread).bind(run).execute(&mut *tx).await.unwrap();
	tx.commit().await.unwrap();
	let upgrade = migration_in(&plan.migrations, checkpoints.0, checkpoints.1);
	executor
		.apply_migrations(std::slice::from_ref(&upgrade))
		.await
		.unwrap();
	let drop_stops = migration_in(&plan.migrations, stops.0, stops.1);
	let error = executor
		.apply_migrations(std::slice::from_ref(&drop_stops))
		.await
		.unwrap_err();
	assert!(
		error
			.to_string()
			.contains("Unconfirmed delegated Node stops"),
		"{error}"
	);
	let mut tx = aidash_server::database::scope::begin_fixture_deployment(&pool)
		.await
		.unwrap();
	let rows: Vec<(Uuid,Uuid,i64,String,Option<String>)> = sqlx::query_as("SELECT id,stint_id,position,state,digest FROM execution_layer_checkpoints WHERE layer_id=$1 ORDER BY position").bind(layer).fetch_all(&mut *tx).await.unwrap();
	assert_eq!(rows.len(), 4);
	for (i, (id, stint, position, state, digest)) in rows.into_iter().enumerate() {
		let n = i + 1;
		assert_eq!(id, Uuid::from_u128(n as u128));
		assert_eq!(stint, id);
		assert_eq!(position, i as i64);
		assert_eq!(state, if n == 4 { "pending" } else { "saved" });
		assert_eq!(digest, (n != 4).then(|| format!("sha256:{n:064x}")));
	}
	assert_eq!(
		sqlx::query(
			"UPDATE task_plan_node_stops SET confirmed_at=now() WHERE task_id=$1 AND confirmed_at IS NULL"
		)
		.bind(task)
		.execute(&mut *tx)
		.await
		.unwrap()
		.rows_affected(),
		1
	);
	tx.commit().await.unwrap();
	executor.apply_migrations(&[drop_stops]).await.unwrap();
	assert!(
		sqlx::query_scalar::<_, bool>("SELECT to_regclass('public.task_plan_node_stops') IS NULL")
			.fetch_one(&pool)
			.await
			.unwrap()
	);

	// A populated legacy-only layer can return to the old FK and required retry time.
	executor
		.rollback_migrations(std::slice::from_ref(&upgrade))
		.await
		.unwrap();
	let mut tx = aidash_server::database::scope::begin_fixture_deployment(&pool)
		.await
		.unwrap();
	assert_eq!(
		sqlx::query_scalar::<_, i64>(
			"SELECT count(*) FROM execution_layer_checkpoints WHERE layer_id=$1 AND retry_at IS NOT NULL"
		)
		.bind(layer)
		.fetch_one(&mut *tx)
		.await
		.unwrap(),
		4
	);
	tx.commit().await.unwrap();
	executor
		.apply_migrations(std::slice::from_ref(&upgrade))
		.await
		.unwrap();

	// Persist the final writer's pending row and settle its snapshot without a Stint.
	let final_id = Uuid::new_v4();
	let digest = format!("sha256:{}", "cd".repeat(32));
	let mut tx = aidash_server::database::scope::begin_fixture_deployment(&pool)
		.await
		.unwrap();
	sqlx::query("INSERT INTO execution_layer_checkpoints (id,tenant,scratch_space_id,layer_id,task_generation,ended_at,state,kind,final_generation,position,requested) VALUES ($1,'acme',$2,$3,1,now(),'pending','final',1,4,true)").bind(final_id).bind(space).bind(layer).execute(&mut *tx).await.unwrap();
	sqlx::query(
		"UPDATE execution_layer_checkpoints SET state='saved', requested=false, digest=$2 WHERE id=$1",
	)
	.bind(final_id)
	.bind(&digest)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let error = executor.rollback_migrations(&[upgrade]).await.unwrap_err();
	assert!(
		error
			.to_string()
			.contains("Cannot downgrade execution/0301"),
		"{error}"
	);
	let mut tx = aidash_server::database::scope::begin_fixture_deployment(&pool)
		.await
		.unwrap();
	let saved: String = sqlx::query_scalar("SELECT digest FROM execution_layer_checkpoints WHERE id=$1 AND kind='final' AND stint_id IS NULL AND state='saved'").bind(final_id).fetch_one(&mut *tx).await.unwrap();
	assert_eq!(saved, digest);
	assert!(sqlx::query_scalar::<_,bool>("SELECT relforcerowsecurity AND to_regprocedure('public.aidash_record_stint_end()') IS NOT NULL FROM pg_class WHERE oid='public.execution_layer_checkpoints'::regclass").fetch_one(&mut *tx).await.unwrap());
	tx.commit().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn card_judge_requests_migration_applies_enforces_rls_uniqueness_and_rolls_back(
	#[future] fresh_database: MigrationFixture,
) {
	let fixture = fresh_database.await;
	fixture.migrate().await;
	fixture.tenant_root("acme").await;
	let pool = fixture.connection.clone().into_postgres().unwrap();

	let (thread, task, run) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
	let mut seed = aidash_server::database::native::Pool::from(pool.clone())
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	seed.execute("SET LOCAL session_replication_role = replica", vec![])
		.await
		.unwrap();
	aidash_server::database::lock_order::execute_fresh_row(
		&mut *seed,
		aidash_server::database::lock_order::LockResource::Tasks,
		aidash_server::database::lock_order::LockKey::Uuid(task),
		None,
		|insert| {
			insert
				.columns([
					"id",
					"tenant",
					"thread_id",
					"title",
					"description",
					"status",
					"owner",
					"revision",
					"created_by",
				])
				.values_panic::<_, reinhardt::query::Value>([
					task.into(),
					"acme".into(),
					thread.into(),
					"Judge item".into(),
					"Item task".into(),
					"RUNNING".into(),
					"agent".into(),
					1_i64.into(),
					"alice".into(),
				]);
		},
	)
	.await
	.unwrap();
	aidash_server::database::lock_order::execute_fresh_row(
		&mut *seed,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		aidash_server::database::lock_order::LockKey::Uuid(run),
		None,
		|insert| {
			insert
				.columns([
					"id",
					"tenant",
					"task_id",
					"thread_id",
					"node",
					"home_node",
					"agent_id",
					"agent_version",
					"phase",
					"control",
					"control_source",
					"pending",
					"context",
					"revision",
				])
				.values_panic::<_, reinhardt::query::Value>([
					run.into(),
					"acme".into(),
					task.into(),
					thread.into(),
					"acme".into(),
					"aidash://migration/acme".into(),
					"agent".into(),
					"1.0.0".into(),
					"THINKING".into(),
					"ACTIVE".into(),
					"tenant".into(),
					json!([]).into(),
					json!({}).into(),
					1_i64.into(),
				]);
		},
	)
	.await
	.unwrap();
	seed.commit().await.unwrap();

	let mut tx = aidash_server::database::scope::begin_fixture_deployment(&pool)
		.await
		.unwrap();
	// RLS must be enabled and forced with the tenant_isolation policy.
	let (rls, force_rls, policy_count): (bool, bool, i64) = sqlx::query_as(
		"SELECT c.relrowsecurity, c.relforcerowsecurity, \
		 (SELECT count(*) FROM pg_policies p WHERE p.schemaname = 'public' \
		  AND p.tablename = 'card_judge_requests' AND p.policyname = 'tenant_isolation') \
		 FROM pg_class c WHERE c.oid = 'public.card_judge_requests'::regclass",
	)
	.fetch_one(&mut *tx)
	.await
	.unwrap();
	assert!(rls && force_rls && policy_count == 1);

	// `card_id` is a routing hint only: zero FKs may reference `card_heads`.
	let card_head_fks: i64 = sqlx::query_scalar(
		"SELECT count(*) FROM pg_constraint \
		 WHERE conrelid = 'public.card_judge_requests'::regclass \
		 AND contype = 'f' AND confrelid = 'public.card_heads'::regclass",
	)
	.fetch_one(&mut *tx)
	.await
	.unwrap();
	assert_eq!(card_head_fks, 0);

	// Tenant FK to `tenants(name)` must exist.
	let tenant_fks: i64 = sqlx::query_scalar(
		"SELECT count(*) FROM pg_constraint \
		 WHERE conrelid = 'public.card_judge_requests'::regclass \
		 AND contype = 'f' AND confrelid = 'public.tenants'::regclass",
	)
	.fetch_one(&mut *tx)
	.await
	.unwrap();
	assert_eq!(tenant_fks, 1);

	// Local no-receipt row with a deterministic non-empty logical ID succeeds.
	let insert_sql = "INSERT INTO public.card_judge_requests (\
		id, tenant, card_id, creator_run_id, queue_name, item_id, item_task_id, \
		item_attempt_id, judge_generation, logical_judgment_id, is_paid, \
		receipt_key, receipt_identity, snapshot_revision, snapshot_phase, \
		candidate_snapshot, payload\
		) VALUES ($1, 'acme', $2, $3, 'pages', 'p1', $4, 1, $5, $6, $7, $8, $9, 1, 'ready_to_judge', '{}'::jsonb, '{}'::jsonb)";
	sqlx::query(insert_sql)
		.bind(Uuid::new_v4())
		.bind(Uuid::new_v4()) // unreferenced routing hint (no card_heads row)
		.bind(run)
		.bind(task)
		.bind(0_i64)
		.bind("wq-judge-local:1:a1:g0:r0:met")
		.bind(false)
		.bind(None::<&str>)
		.bind(None::<&str>)
		.execute(&mut *tx)
		.await
		.unwrap();

	// Paid row succeeds with receipt fields, and duplicate (tenant, task, attempt, gen)
	// fails with 23505 even when receipt_key differs.
	sqlx::query(insert_sql)
		.bind(Uuid::new_v4())
		.bind(Uuid::new_v4())
		.bind(run)
		.bind(task)
		.bind(1_i64)
		.bind("wq-judge-paid:1:a1:g1")
		.bind(true)
		.bind(Some("rcpt-a"))
		.bind(Some("ident-a"))
		.execute(&mut *tx)
		.await
		.unwrap();
	sqlx::query("SAVEPOINT dup_gen")
		.execute(&mut *tx)
		.await
		.unwrap();
	let dup = sqlx::query(insert_sql)
		.bind(Uuid::new_v4())
		.bind(Uuid::new_v4())
		.bind(run)
		.bind(task)
		.bind(1_i64)
		.bind("wq-judge-paid:1:a1:g1-other")
		.bind(true)
		.bind(Some("rcpt-b"))
		.bind(Some("ident-b"))
		.execute(&mut *tx)
		.await
		.unwrap_err();
	assert_eq!(
		dup.as_database_error().unwrap().code().as_deref(),
		Some("23505")
	);
	sqlx::query("ROLLBACK TO SAVEPOINT dup_gen")
		.execute(&mut *tx)
		.await
		.unwrap();

	// Empty logical_judgment_id and paid row missing receipt_key both fail CHECK (23514).
	for (sp, logical_id, is_paid, receipt_key, receipt_identity) in [
		("bad_local", "   ", false, None::<&str>, None::<&str>),
		("bad_paid", "wq-judge-paid:bad", true, None, None),
	] {
		sqlx::query(&format!("SAVEPOINT {sp}"))
			.execute(&mut *tx)
			.await
			.unwrap();
		let err = sqlx::query(insert_sql)
			.bind(Uuid::new_v4())
			.bind(Uuid::new_v4())
			.bind(run)
			.bind(task)
			.bind(2_i64)
			.bind(logical_id)
			.bind(is_paid)
			.bind(receipt_key)
			.bind(receipt_identity)
			.execute(&mut *tx)
			.await
			.unwrap_err();
		assert_eq!(
			err.as_database_error().unwrap().code().as_deref(),
			Some("23514")
		);
		sqlx::query(&format!("ROLLBACK TO SAVEPOINT {sp}"))
			.execute(&mut *tx)
			.await
			.unwrap();
	}
	tx.commit().await.unwrap();

	let history =
		FilesystemSource::new(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"))
			.all_migrations()
			.await
			.unwrap();
	let mut executor = DatabaseMigrationExecutor::new(fixture.connection.clone())
		.with_migration_history(history.clone());
	let target = [migration_in(
		&history,
		"execution",
		"0332_card_judge_requests",
	)];
	executor.rollback_migrations(&target).await.unwrap();
	assert!(
		sqlx::query_scalar::<_, bool>("SELECT to_regclass('public.card_judge_requests') IS NULL")
			.fetch_one(&pool)
			.await
			.unwrap()
	);
	executor.apply_migrations(&target).await.unwrap();
	assert!(
		sqlx::query_scalar::<_, bool>(
			"SELECT to_regclass('public.card_judge_requests') IS NOT NULL"
		)
		.fetch_one(&pool)
		.await
		.unwrap()
	);
}

#[rstest]
#[tokio::test]
async fn settle_wait_migration_upgrades_in_flight_requests_and_rolls_back(
	#[future] fresh_database: MigrationFixture,
) {
	let fixture = fresh_database.await;
	fixture
		.migrate_excluding(&[("execution", "0326_settle_wait_state")])
		.await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let history =
		FilesystemSource::new(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"))
			.all_migrations()
			.await
			.unwrap();
	let mut executor = DatabaseMigrationExecutor::new(fixture.connection.clone())
		.with_migration_history(history.clone());
	let target = migration_in(&history, "execution", "0326_settle_wait_state");

	let tenant = "acme";
	fixture.tenant_root(tenant).await;
	let node = aidash_domain::nodes::NodeName::derived(tenant).to_string();
	let home = format!("aidash://migration/{node}");
	let scratch = fixture.scratch_space(tenant).await;
	let run_id = Uuid::new_v4();
	let task_id = Uuid::new_v4();
	let card_id = Uuid::new_v4();
	let legacy_thinking = json!({
		"state_version": 1,
		"data": {
			"force_thread_read_compaction": true,
			"deferred_thread_read": null,
			"deferred_skill_read": null,
			"deferred_thread_observation": null,
			"selected_media": [],
			"media_intake_through_seq": null,
			"deferred_run_message_reads": []
		},
		"recovery": {"retry": null}
	});
	sqlx::query(
		"INSERT INTO threads (id, tenant, node, title, revision, scratch_space_id, created_by) \
		 VALUES ($1, $2, $3, 'Legacy Card', 0, $4, 'alice')",
	)
	.bind(card_id)
	.bind(tenant)
	.bind(&node)
	.bind(scratch)
	.execute(&pool)
	.await
	.unwrap();
	sqlx::query(
		"INSERT INTO tasks (id, tenant, thread_id, title, description, status, owner, revision, created_by) \
		 VALUES ($1, $2, $3, 'Legacy Task', 'desc', 'RUNNING', 'alice', 0, 'alice')",
	)
	.bind(task_id)
	.bind(tenant)
	.bind(card_id)
	.execute(&pool)
	.await
	.unwrap();
	sqlx::query(
		"INSERT INTO task_executions (id, tenant, task_id, thread_id, node, home_node, agent_id, agent_version, \
		 phase, control, control_source, context, pending, causes) \
		 VALUES ($1, $2, $3, $4, $5, $6, 'agent', '1', \
		 'THINKING', 'ACTIVE', 'tenant', '[]'::jsonb, $7, '{\"current_wait\":{\"kind\":\"settle\",\"detail\":\"Settling\"}}'::jsonb)",
	)
	.bind(run_id)
	.bind(tenant)
	.bind(task_id)
	.bind(card_id)
	.bind(&node)
	.bind(&home)
	.bind(&legacy_thinking)
	.execute(&pool)
	.await
	.unwrap();
	sqlx::query(
		"INSERT INTO settle_requests (run_id, tenant, card_id, task_id, owner, completion_key, completion, abandon, tracked, control_revision) \
		 VALUES ($1, $2, $3, $4, 'alice', 'legacy-key', '{}'::jsonb, '[]'::jsonb, false, 0)",
	)
	.bind(run_id)
	.bind(tenant)
	.bind(card_id)
	.bind(task_id)
	.execute(&pool)
	.await
	.unwrap();

	// The Run's Stint is open. The upgrade writes Settle Wait and must not end
	// it, as entering Settle Wait does not.
	let stint = Uuid::new_v4();
	sqlx::query(
		"INSERT INTO stints (id, tenant, run_id, agent_id, agent_version, node, started_at) \
		 VALUES ($1, $2, $3, 'agent', '1', $4, now())",
	)
	.bind(stint)
	.bind(tenant)
	.bind(run_id)
	.bind(&node)
	.execute(&pool)
	.await
	.unwrap();

	// Forward migration upgrades the in-flight row into WaitingState::Settle.
	fixture.migrate().await;
	assert!(
		sqlx::query_scalar::<_, bool>("SELECT ended_at IS NULL FROM stints WHERE id = $1")
			.bind(stint)
			.fetch_one(&pool)
			.await
			.unwrap(),
		"the upgrade must not end the Stint of a Run in Settle Wait"
	);
	let (request_id, phase, pending): (Uuid, String, Value) = sqlx::query_as(
		"SELECT sr.request_id, te.phase::text, te.pending \
		 FROM settle_requests sr JOIN task_executions te ON te.id = sr.run_id \
		 WHERE sr.run_id = $1",
	)
	.bind(run_id)
	.fetch_one(&pool)
	.await
	.unwrap();
	assert_eq!(request_id, run_id);
	assert_eq!(phase, "WAITING");
	assert_eq!(pending["data"]["reason"], "settle");
	assert_eq!(pending["data"]["request_id"], json!(run_id));
	assert_eq!(pending["data"]["resume"]["phase"], "THINKING");
	let (decoded, _) =
		aidash_domain::run_state::decode(aidash_domain::RunPhase::Waiting, pending).unwrap();
	assert!(matches!(
		decoded.settle_wait(),
		Some((id, aidash_domain::ResumeState::Thinking(t)))
			if id == run_id && t.force_thread_read_compaction
	));

	// Backward migration restores the exact legacy THINKING state.
	executor.rollback_migrations(&[target]).await.unwrap();
	let (restored_phase, restored_pending, restored_causes): (String, Value, Value) =
		sqlx::query_as("SELECT phase::text, pending, causes FROM task_executions WHERE id = $1")
			.bind(run_id)
			.fetch_one(&pool)
			.await
			.unwrap();
	assert_eq!(restored_phase, "THINKING");
	assert_eq!(restored_pending, legacy_thinking);
	assert_eq!(restored_causes["current_wait"]["kind"], "settle");
}

#[rstest]
#[tokio::test]
async fn queue_limit_reversal_drops_cleared_caps_and_keeps_the_others(
	#[future] fresh_database: MigrationFixture,
) {
	// Arrange: one cap in force and one a person cleared.
	let fixture = fresh_database.await;
	fixture
		.migrate_excluding(&[("workspaces", "0157_task_updated_at")])
		.await;
	fixture.tenant_root("acme").await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let mut tx = aidash_server::database::native::Pool::from(pool.clone())
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	// The rows name no real Thread.
	aidash_server::database::native::query("SET LOCAL session_replication_role = replica")
		.execute(&mut *tx)
		.await
		.unwrap();
	let mut caps = Query::insert();
	caps.into_table(Alias::new("thread_queue_limits")).columns(
		[
			"tenant",
			"thread_id",
			"queue",
			"max_concurrency",
			"why_limit",
			"revision",
			"updated_by",
			"updated_at",
			"cleared",
		]
		.map(Alias::new),
	);
	let thread = Uuid::new_v4();
	for (queue, cleared) in [("kept", false), ("removed", true)] {
		caps.values_panic([
			Expr::value("acme"),
			Expr::value(thread),
			Expr::value(queue),
			Expr::value(2_i64),
			Expr::value("Renderer quota"),
			Expr::value(3_i64),
			Expr::value("alice"),
			Expr::value(chrono::Utc::now()),
			Expr::value(cleared),
		]);
	}
	aidash_server::database::native::query(&caps.to_string(PostgresQueryBuilder))
		.execute(&mut *tx)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	let source = FilesystemSource::new(fixture.directory.path().join("migrations"));
	let migration = source
		.get_migration("workspaces", "0156_queue_limit_tombstones")
		.await
		.unwrap();
	let mut executor = DatabaseMigrationExecutor::new(fixture.connection.clone())
		.with_migration_history(source.all_migrations().await.unwrap());
	let queues = Query::select()
		.column(Alias::new("queue"))
		.from(Alias::new("thread_queue_limits"))
		.to_string(PostgresQueryBuilder);

	// Act
	executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap();

	// Assert: the older schema must not read a cleared cap as one in force.
	let left: Vec<String> = sqlx::query_scalar(&queues).fetch_all(&pool).await.unwrap();
	assert_eq!(left, ["kept"]);

	// Act / Assert: the upgrade keeps the remaining cap in force.
	executor
		.apply_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap();
	let cleared: bool = sqlx::query_scalar("SELECT cleared FROM thread_queue_limits")
		.fetch_one(&pool)
		.await
		.unwrap();
	assert!(!cleared);
}

#[rstest]
#[tokio::test]
async fn lineage_reversal_refuses_while_corrections_of_closed_threads_or_taints_exist(
	#[future] fresh_database: MigrationFixture,
) {
	// Arrange: a Task that corrects a closed Thread, and a confirmed taint.
	let fixture = fresh_database.await;
	fixture.migrate().await;
	fixture.tenant_root("acme").await;
	let pool = fixture.connection.clone().into_postgres().unwrap();
	let task = Uuid::new_v4();
	let mut tx = aidash_server::database::native::Pool::from(pool.clone())
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	aidash_server::database::native::query("SET LOCAL session_replication_role = replica")
		.execute(&mut *tx)
		.await
		.unwrap();
	aidash_server::database::lock_order::execute_fresh_row(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::Tasks,
		aidash_server::database::lock_order::LockKey::Uuid(task),
		None,
		|insert| {
			insert
				.columns(
					[
						"id",
						"tenant",
						"thread_id",
						"title",
						"description",
						"created_by",
						"requirements",
					]
					.map(reinhardt::query::Alias::new),
				)
				.values_panic([
					reinhardt::query::Expr::value(task),
					reinhardt::query::Expr::value("acme"),
					reinhardt::query::Expr::value(Uuid::new_v4()),
					reinhardt::query::Expr::value("Correct"),
					reinhardt::query::Expr::value("Fix row 12"),
					reinhardt::query::Expr::value("alice"),
					reinhardt::query::Expr::value(json!({"corrects_closed_root_deliverable": {
						"root_thread_id": Uuid::new_v4(),
						"deliverable_ids": [Uuid::new_v4()],
						"reason": "Row 12 is wrong",
					}})),
				]);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	sqlx::query(
		"INSERT INTO workspace_deliverable_lineage_events
		 (id, tenant, root_task_id, event_kind, source_event_id, deliverable_id, payload)
		 VALUES ($1, 'acme', $2, 'taint', $3, $4, '{}'::jsonb)",
	)
	.bind(Uuid::new_v4())
	.bind(Uuid::new_v4())
	.bind(Uuid::new_v4())
	.bind(Uuid::new_v4())
	.execute(&pool)
	.await
	.unwrap();
	let source = FilesystemSource::new(fixture.directory.path().join("migrations"));
	let migration = source
		.get_migration("workspaces", "0155_deliverable_lineage_taint")
		.await
		.unwrap();
	let mut executor = DatabaseMigrationExecutor::new(fixture.connection.clone())
		.with_migration_history(source.all_migrations().await.unwrap());
	let upgraded = constraint_definition(&pool, "tasks_content").await;

	// Act / Assert: each kind of record refuses by name and nothing changes.
	for (reason, remove) in [
		("Tasks correct a closed Thread", None),
		(
			"confirmed Deliverable Taints exist",
			Some("DELETE FROM workspace_deliverable_lineage_events"),
		),
	] {
		let error = executor
			.rollback_migrations(std::slice::from_ref(&migration))
			.await
			.unwrap_err()
			.to_string();
		assert!(error.contains(reason), "{error}");
		assert_eq!(
			constraint_definition(&pool, "tasks_content").await,
			upgraded
		);
		match remove {
			Some(events) => {
				sqlx::query(events).execute(&pool).await.unwrap();
			}

			None => {
				let mut tx = aidash_server::database::native::Pool::from(pool.clone())
					.begin(&aidash_application::tenancy::TEST_FIXTURE)
					.await
					.unwrap();
				aidash_server::database::lock_order::execute_delete_for(
					&mut *tx,
					aidash_server::database::lock_order::LockResource::Tasks,
					vec![aidash_server::database::lock_order::LockKey::Uuid(task)],
					true,
					|delete| {
						delete.and_where(
							reinhardt::query::Expr::col(reinhardt::query::Alias::new("id"))
								.eq(reinhardt::query::Expr::value(task)),
						);
					},
				)
				.await
				.unwrap();
				tx.commit().await.unwrap();
			}
		}
	}

	// Act / Assert: without them the reversal and the upgrade both run.
	executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap();
	assert!(
		!constraint_definition(&pool, "tasks_content")
			.await
			.contains("corrects_closed_root_deliverable")
	);
	executor
		.apply_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap();
	assert_eq!(
		constraint_definition(&pool, "tasks_content").await,
		upgraded
	);
}

#[rstest]
#[tokio::test]
async fn pod_heartbeats_physical_keys_and_rollback_preserve_timestamps(
	#[future] fresh_database: MigrationFixture,
) {
	let fixture = fresh_database.await;
	fixture.migrate().await;
	fixture.tenant_root("acme").await;
	let space = fixture.scratch_space("acme").await;
	let pool = fixture.connection.clone().into_postgres().unwrap();

	// Physical unique key, composite FK, and forced RLS must all exist after apply.
	let unique_key = constraint_definition(&pool, "execution_task_pods_heartbeat_key").await;
	assert!(
		unique_key.contains("UNIQUE (tenant, scratch_space_id, id)"),
		"{unique_key}"
	);
	let pod_fk = constraint_definition(&pool, "execution_pod_heartbeats_pod_fk").await;
	assert!(
		pod_fk.contains("FOREIGN KEY (tenant, scratch_space_id, pod_id)"),
		"{pod_fk}"
	);
	let rls: (bool, bool) = sqlx::query_as(
		"SELECT relrowsecurity, relforcerowsecurity FROM pg_class WHERE oid = 'execution_pod_heartbeats'::regclass",
	)
	.fetch_one(&pool)
	.await
	.unwrap();
	assert_eq!(rls, (true, true));

	// Seed a running Pod attached to a Layer; the trigger prepares its heartbeat row.
	let node = aidash_domain::nodes::NodeName::derived("acme").to_string();
	let (thread, task, base, layer, pod) = (
		Uuid::new_v4(),
		Uuid::new_v4(),
		Uuid::new_v4(),
		Uuid::new_v4(),
		Uuid::new_v4(),
	);
	let earlier = chrono::Utc::now() - chrono::Duration::seconds(60);
	let renewed_observed = chrono::Utc::now() + chrono::Duration::seconds(30);
	let renewed_lease = chrono::Utc::now() + chrono::Duration::seconds(90);
	{
		let mut tx = aidash_server::database::native::Pool::from(pool.clone())
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
		aidash_server::database::lock_order::execute_fresh_row(
			&mut *tx,
			aidash_server::database::lock_order::LockResource::Threads,
			aidash_server::database::lock_order::LockKey::Uuid(thread),
			None,
			|insert| {
				insert
					.columns(
						[
							"id",
							"tenant",
							"node",
							"title",
							"revision",
							"scratch_space_id",
							"created_by",
						]
						.map(reinhardt::query::Alias::new),
					)
					.values_panic([
						reinhardt::query::Expr::value(thread),
						reinhardt::query::Expr::value("acme"),
						reinhardt::query::Expr::value(node.as_str()),
						reinhardt::query::Expr::value("HB"),
						reinhardt::query::Expr::value(1_i64),
						reinhardt::query::Expr::value(space),
						reinhardt::query::Expr::value("alice"),
					]);
			},
		)
		.await
		.unwrap();
		aidash_server::database::lock_order::execute_fresh_row(
			&mut *tx,
			aidash_server::database::lock_order::LockResource::Tasks,
			aidash_server::database::lock_order::LockKey::Uuid(task),
			None,
			|insert| {
				insert
					.columns(
						[
							"id",
							"tenant",
							"thread_id",
							"title",
							"description",
							"status",
							"owner",
							"revision",
							"created_by",
						]
						.map(reinhardt::query::Alias::new),
					)
					.values_panic([
						reinhardt::query::Expr::value(task),
						reinhardt::query::Expr::value("acme"),
						reinhardt::query::Expr::value(thread),
						reinhardt::query::Expr::value("HB"),
						reinhardt::query::Expr::value("Fixture"),
						reinhardt::query::Expr::value("RUNNING"),
						reinhardt::query::Expr::value("agent"),
						reinhardt::query::Expr::value(1_i64),
						reinhardt::query::Expr::value("alice"),
					]);
			},
		)
		.await
		.unwrap();
		aidash_server::database::native::query("INSERT INTO execution_space_base_versions (id,tenant,scratch_space_id,digest,manifest_bytes,is_current,created_at) VALUES ($1,'acme',$2,$3,0,true,now())")
			.bind(base).bind(space).bind(format!("sha256:{}", "ab".repeat(32))).execute(&mut *tx).await.unwrap();
		aidash_server::database::native::query("INSERT INTO execution_task_layers (id,tenant,scratch_space_id,task_id,task_generation,base_version_id,storage_bytes,last_active_at) VALUES ($1,'acme',$2,$3,1,$4,21474836480,$5)")
			.bind(layer).bind(space).bind(task).bind(base).bind(earlier).execute(&mut *tx).await.unwrap();
		aidash_server::database::native::query("INSERT INTO execution_task_pods (id,tenant,scratch_space_id,layer_id,task_id,generation,state,image,cpu_millis,memory_bytes,storage_bytes,last_active_at,lease_expires_at) VALUES ($1,'acme',$2,$3,$4,1,'running','runner:test',1000,1073741824,21474836480,$5,$5)")
			.bind(pod).bind(space).bind(layer).bind(task).bind(earlier).execute(&mut *tx).await.unwrap();
		aidash_server::database::native::query(
			"UPDATE execution_pod_heartbeats SET observed_at = $2, lease_expires_at = $3 WHERE pod_id = $1",
		)
		.bind(pod)
		.bind(renewed_observed)
		.bind(renewed_lease)
		.execute(&mut *tx)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}

	// Roll back 0337_pod_heartbeats: timestamps must fold into execution_task_pods and
	// execution_task_layers and the physical unique key must be dropped cleanly.
	let source = FilesystemSource::new(fixture.directory.path().join("migrations"));
	let migration = source
		.get_migration("execution", "0337_pod_heartbeats")
		.await
		.unwrap();
	let mut executor = DatabaseMigrationExecutor::new(fixture.connection.clone())
		.with_migration_history(source.all_migrations().await.unwrap());
	executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap();

	let (pod_active, pod_lease): (
		chrono::DateTime<chrono::Utc>,
		Option<chrono::DateTime<chrono::Utc>>,
	) = sqlx::query_as(
		"SELECT last_active_at, lease_expires_at FROM execution_task_pods WHERE id = $1",
	)
	.bind(pod)
	.fetch_one(&pool)
	.await
	.unwrap();
	let layer_active: chrono::DateTime<chrono::Utc> =
		sqlx::query_scalar("SELECT last_active_at FROM execution_task_layers WHERE id = $1")
			.bind(layer)
			.fetch_one(&pool)
			.await
			.unwrap();
	assert_eq!(pod_active.timestamp(), renewed_observed.timestamp());
	assert_eq!(pod_lease.unwrap().timestamp(), renewed_lease.timestamp());
	assert_eq!(layer_active.timestamp(), renewed_observed.timestamp());
	let remaining_key: i64 = sqlx::query_scalar(
		"SELECT count(*) FROM pg_constraint WHERE conname = 'execution_task_pods_heartbeat_key'",
	)
	.fetch_one(&pool)
	.await
	.unwrap();
	assert_eq!(remaining_key, 0);

	// Re-apply 0337_pod_heartbeats cleanly at the combined head.
	executor.apply_migrations(&[migration]).await.unwrap();
	assert!(
		constraint_definition(&pool, "execution_task_pods_heartbeat_key")
			.await
			.contains("UNIQUE (tenant, scratch_space_id, id)")
	);
}
