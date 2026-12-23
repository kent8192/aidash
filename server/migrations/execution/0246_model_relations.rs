// reinhardt-migration-source: 1
// Record existing PostgreSQL foreign keys in the ORM state without changing the database.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0246_model_relations", "execution")
		.add_dependency("execution", "0245_external_agent_sign_in_state")
		.atomic(true)
		.state_only(true)
		.add_operation(Operation::AddConstraintDefinition {
			table: "agent_plugin_data".into(),
			constraint: Constraint::ForeignKey {
				name: "agent_plugin_data_scratch_space_fkey".into(),
				columns: vec!["tenant".into(), "scratch_space_id".into()],
				referenced_table: "scratch_spaces".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "approval_observation_attempts".into(),
			constraint: Constraint::ForeignKey {
				name: "approval_observation_attempt_owner".into(),
				columns: vec!["tenant".into(), "observation".into()],
				referenced_table: "approval_observations".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::Restrict,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "approval_observation_population".into(),
			constraint: Constraint::ForeignKey {
				name: "approval_observation_population_run".into(),
				columns: vec!["tenant".into(), "run_id".into()],
				referenced_table: "task_executions".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::Restrict,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "approval_observations".into(),
			constraint: Constraint::ForeignKey {
				name: "approval_observations_run".into(),
				columns: vec!["tenant".into(), "run_id".into()],
				referenced_table: "task_executions".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::Restrict,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "core_live_previews".into(),
			constraint: Constraint::ForeignKey {
				name: "core_live_previews_run_fkey".into(),
				columns: vec!["tenant".into(), "run_id".into()],
				referenced_table: "task_executions".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "core_preview_sessions".into(),
			constraint: Constraint::ForeignKey {
				name: "core_preview_sessions_preview_fkey".into(),
				columns: vec!["tenant".into(), "preview_id".into()],
				referenced_table: "core_previews".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "core_preview_tickets".into(),
			constraint: Constraint::ForeignKey {
				name: "core_preview_tickets_preview_fkey".into(),
				columns: vec!["tenant".into(), "preview_id".into()],
				referenced_table: "core_previews".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "core_tus_upload_parts".into(),
			constraint: Constraint::ForeignKey {
				name: "core_tus_upload_parts_upload_fkey".into(),
				columns: vec!["tenant".into(), "upload_id".into()],
				referenced_table: "core_tus_uploads".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "drive_csv_keys".into(),
			constraint: Constraint::ForeignKey {
				name: "drive_csv_keys_drive_id_fk".into(),
				columns: vec!["tenant".into(), "drive_id".into()],
				referenced_table: "drives".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "drive_entries".into(),
			constraint: Constraint::ForeignKey {
				name: "drive_entries_drives_fkey".into(),
				columns: vec!["tenant".into(), "drive_id".into()],
				referenced_table: "drives".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "drive_job_blobs".into(),
			constraint: Constraint::ForeignKey {
				name: "drive_job_blobs_drive_jobs_fkey".into(),
				columns: vec!["tenant".into(), "job_id".into()],
				referenced_table: "drive_jobs".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "drive_jobs".into(),
			constraint: Constraint::ForeignKey {
				name: "drive_jobs_drives_fkey".into(),
				columns: vec!["tenant".into(), "drive_id".into()],
				referenced_table: "drives".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "drive_read_dependencies".into(),
			constraint: Constraint::ForeignKey {
				name: "drive_read_dependencies_run_id_fk".into(),
				columns: vec!["tenant".into(), "run_id".into()],
				referenced_table: "task_executions".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "drive_snapshot_pins".into(),
			constraint: Constraint::ForeignKey {
				name: "drive_snapshot_pins_drive_id_fk".into(),
				columns: vec!["tenant".into(), "drive_id".into()],
				referenced_table: "drives".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "drive_snapshot_pins".into(),
			constraint: Constraint::ForeignKey {
				name: "drive_snapshot_pins_run_id_fk".into(),
				columns: vec!["tenant".into(), "run_id".into()],
				referenced_table: "task_executions".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "drive_trash".into(),
			constraint: Constraint::ForeignKey {
				name: "drive_trash_drive_entries_fkey".into(),
				columns: vec!["tenant".into(), "entry_id".into()],
				referenced_table: "drive_entries".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "drive_trash".into(),
			constraint: Constraint::ForeignKey {
				name: "drive_trash_drives_fkey".into(),
				columns: vec!["tenant".into(), "drive_id".into()],
				referenced_table: "drives".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "drive_versions".into(),
			constraint: Constraint::ForeignKey {
				name: "drive_versions_drives_fkey".into(),
				columns: vec!["tenant".into(), "drive_id".into()],
				referenced_table: "drives".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "egress_scope_connections".into(),
			constraint: Constraint::ForeignKey {
				name: "egress_scope_connections_scope_fkey".into(),
				columns: vec!["tenant".into(), "node".into(), "scope_id".into()],
				referenced_table: "egress_scope_state".into(),
				referenced_columns: vec!["tenant".into(), "node".into(), "scope_id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "egress_scope_daily".into(),
			constraint: Constraint::ForeignKey {
				name: "egress_scope_daily_scope_fkey".into(),
				columns: vec!["tenant".into(), "node".into(), "scope_id".into()],
				referenced_table: "egress_scope_state".into(),
				referenced_columns: vec!["tenant".into(), "node".into(), "scope_id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "egress_scope_events".into(),
			constraint: Constraint::ForeignKey {
				name: "egress_scope_events_scope_fkey".into(),
				columns: vec!["tenant".into(), "node".into(), "scope_id".into()],
				referenced_table: "egress_scope_state".into(),
				referenced_columns: vec!["tenant".into(), "node".into(), "scope_id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "egress_scope_refusals".into(),
			constraint: Constraint::ForeignKey {
				name: "egress_scope_refusals_scope_fkey".into(),
				columns: vec!["tenant".into(), "node".into(), "scope_id".into()],
				referenced_table: "egress_scope_state".into(),
				referenced_columns: vec!["tenant".into(), "node".into(), "scope_id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "execution_layer_checkpoints".into(),
			constraint: Constraint::ForeignKey {
				name: "execution_layer_checkpoints_layer_id_fk".into(),
				columns: vec!["tenant".into(), "layer_id".into()],
				referenced_table: "execution_task_layers".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "execution_space_base_blobs".into(),
			constraint: Constraint::ForeignKey {
				name: "execution_space_base_blobs_version_fk".into(),
				columns: vec![
					"tenant".into(),
					"scratch_space_id".into(),
					"version_id".into(),
				],
				referenced_table: "execution_space_base_versions".into(),
				referenced_columns: vec!["tenant".into(), "scratch_space_id".into(), "id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "execution_space_base_versions".into(),
			constraint: Constraint::ForeignKey {
				name: "execution_space_base_versions_space_fk".into(),
				columns: vec!["tenant".into(), "scratch_space_id".into()],
				referenced_table: "scratch_spaces".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "execution_task_layers".into(),
			constraint: Constraint::ForeignKey {
				name: "execution_task_layers_base_fk".into(),
				columns: vec![
					"tenant".into(),
					"scratch_space_id".into(),
					"base_version_id".into(),
				],
				referenced_table: "execution_space_base_versions".into(),
				referenced_columns: vec!["tenant".into(), "scratch_space_id".into(), "id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "execution_task_layers".into(),
			constraint: Constraint::ForeignKey {
				name: "task_layer_inherited_version_fk".into(),
				columns: vec![
					"tenant".into(),
					"scratch_space_id".into(),
					"inherited_version_id".into(),
				],
				referenced_table: "execution_space_base_versions".into(),
				referenced_columns: vec!["tenant".into(), "scratch_space_id".into(), "id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "execution_task_layers".into(),
			constraint: Constraint::ForeignKey {
				name: "task_layer_patch_version_fk".into(),
				columns: vec![
					"tenant".into(),
					"scratch_space_id".into(),
					"patch_version_id".into(),
				],
				referenced_table: "execution_space_base_versions".into(),
				referenced_columns: vec!["tenant".into(), "scratch_space_id".into(), "id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "execution_task_layers".into(),
			constraint: Constraint::ForeignKey {
				name: "task_layer_result_version_fk".into(),
				columns: vec![
					"tenant".into(),
					"scratch_space_id".into(),
					"result_version_id".into(),
				],
				referenced_table: "execution_space_base_versions".into(),
				referenced_columns: vec!["tenant".into(), "scratch_space_id".into(), "id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "execution_task_layers".into(),
			constraint: Constraint::ForeignKey {
				name: "task_layer_retained_version_fk".into(),
				columns: vec![
					"tenant".into(),
					"scratch_space_id".into(),
					"retained_version_id".into(),
				],
				referenced_table: "execution_space_base_versions".into(),
				referenced_columns: vec!["tenant".into(), "scratch_space_id".into(), "id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "execution_task_layers".into(),
			constraint: Constraint::ForeignKey {
				name: "task_layer_space_ancestor_fk".into(),
				columns: vec![
					"tenant".into(),
					"scratch_space_id".into(),
					"space_ancestor_id".into(),
				],
				referenced_table: "execution_space_base_versions".into(),
				referenced_columns: vec!["tenant".into(), "scratch_space_id".into(), "id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "execution_task_pods".into(),
			constraint: Constraint::ForeignKey {
				name: "execution_task_pods_layer_fk".into(),
				columns: vec![
					"tenant".into(),
					"scratch_space_id".into(),
					"task_id".into(),
					"layer_id".into(),
				],
				referenced_table: "execution_task_layers".into(),
				referenced_columns: vec![
					"tenant".into(),
					"scratch_space_id".into(),
					"task_id".into(),
					"id".into(),
				],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "generation_requests".into(),
			constraint: Constraint::ForeignKey {
				name: "generation_requests_local_task_id_fkey".into(),
				columns: vec!["tenant".into(), "local_task_id".into()],
				referenced_table: "tasks".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "generation_requests".into(),
			constraint: Constraint::ForeignKey {
				name: "generation_requests_local_thread_id_fkey".into(),
				columns: vec!["tenant".into(), "local_thread_id".into()],
				referenced_table: "authorization_threads".into(),
				referenced_columns: vec!["tenant".into(), "thread_id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "subnode_members".into(),
			constraint: Constraint::ForeignKey {
				name: "subnode_members_added_by_fkey".into(),
				columns: vec!["tenant".into(), "added_by_run_id".into()],
				referenced_table: "task_executions".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "subnodes".into(),
			constraint: Constraint::ForeignKey {
				name: "subnodes_creator_run_fkey".into(),
				columns: vec!["tenant".into(), "creator_run_id".into()],
				referenced_table: "task_executions".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "subnodes".into(),
			constraint: Constraint::ForeignKey {
				name: "subnodes_thread_fkey".into(),
				columns: vec!["tenant".into(), "thread_id".into()],
				referenced_table: "threads".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
}
