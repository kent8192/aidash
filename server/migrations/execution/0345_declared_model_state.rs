// reinhardt-migration-source: 1
// Model state only: indexes and constraints of 0311, 0314, 0323 and 0335, and typed state columns.
// The database keeps what it has (#2262).

use reinhardt::db::migrations::FieldType;
use reinhardt::db::migrations::prelude::*;
pub(super) fn migration() -> Migration {
	Migration::new("0345_declared_model_state", "execution")
		.add_operation(Operation::DropNamedIndex {
			table: "run_context_journals".to_string(),
			name: "journal_archive_digest".to_string(),
			columns: vec!["tenant".to_string(), "archive_digest".to_string()],
			unique: false,
			index_type: None,
			where_clause: Some("archive_digest IS NOT NULL".to_string()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::DropNamedIndex {
			table: "run_context_journals".to_string(),
			name: "journal_maintenance_due".to_string(),
			columns: vec!["maintenance_at".to_string(), "run_id".to_string()],
			unique: false,
			index_type: None,
			where_clause: Some(
				"journal_state IN ('Closed','Archived') OR purge_pending OR erasure_pending"
					.to_string(),
			),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::DropNamedIndex {
			table: "run_leases".to_string(),
			name: "run_leases_until_idx".to_string(),
			columns: vec!["until".to_string()],
			unique: false,
			index_type: None,
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::AlterColumn {
			table: "settle_requests".to_string(),
			column: "request_id".to_string(),
			old_definition: None,
			new_definition: ColumnDefinition::new("request_id", FieldType::Uuid)
				.with_not_null(true)
				.with_unique(false)
				.with_primary_key(false)
				.with_auto_increment(false)
				.with_default(None)
				.with_generated(None)
				.with_domain_option(None),
			mysql_options: None,
		})
		.add_operation(Operation::DropConstraintDefinition {
			table: "execution_external_effect_acknowledgements".to_string(),
			constraint: Constraint::ForeignKey {
				name: "execution_external_effect_acknowledgements_settlement_fkey"
					.to_string(),
				columns: vec!["tenant".to_string(), "settlement_id".to_string()],
				referenced_table: "execution_task_settlements".to_string(),
				referenced_columns: vec!["tenant".to_string(), "id".to_string()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::DropConstraintDefinition {
			table: "execution_external_effect_acknowledgements".to_string(),
			constraint: Constraint::ForeignKey {
				name: "execution_external_effect_acknowledgements_tenants_fkey"
					.to_string(),
				columns: vec!["tenant".to_string()],
				referenced_table: "tenants".to_string(),
				referenced_columns: vec!["name".to_string()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::DropConstraintDefinition {
			table: "execution_task_settlements".to_string(),
			constraint: Constraint::Check {
				name: "execution_task_settlements_disposition".to_string(),
				expression: "CASE WHEN disposition_kind IN ('completed', 'could_not', 'goal_impossible') THEN subject_kind <> 'pre_start_termination' WHEN disposition_kind IN ('budget_stop', 'orphaned_work') THEN subject_kind IN ('run_attempt', 'task_attempt') WHEN disposition_kind = 'abandoned' THEN subject_kind = 'pre_start_termination' ELSE disposition_kind IN ('cancelled', 'failed') END AND (failure_public_code IS NOT NULL) = (disposition_kind = 'failed')"
					.to_string(),
			},
		})
		.add_operation(Operation::DropConstraintDefinition {
			table: "execution_task_settlements".to_string(),
			constraint: Constraint::Check {
				name: "execution_task_settlements_retry_class".to_string(),
				expression: "retry_class IN ('same_goal_eligible', 'requires_goal_or_plan_change', 'requires_human', 'never')"
					.to_string(),
			},
		})
		.add_operation(Operation::DropConstraintDefinition {
			table: "execution_task_settlements".to_string(),
			constraint: Constraint::Check {
				name: "execution_task_settlements_subject".to_string(),
				expression: "CASE subject_kind WHEN 'run_attempt' THEN attempt_id IS NOT NULL AND run_id IS NOT NULL AND queue_name IS NULL AND queue_item_id IS NULL WHEN 'task_attempt' THEN attempt_id IS NOT NULL AND run_id IS NULL AND queue_name IS NULL AND queue_item_id IS NULL WHEN 'queue_item_attempt' THEN attempt_id IS NOT NULL AND run_id IS NULL AND queue_name IS NOT NULL AND queue_item_id IS NOT NULL WHEN 'pre_start_termination' THEN attempt_id IS NULL AND run_id IS NULL AND (queue_name IS NULL) = (queue_item_id IS NULL) ELSE false END"
					.to_string(),
			},
		})
		.add_operation(Operation::DropConstraintDefinition {
			table: "execution_task_settlements".to_string(),
			constraint: Constraint::ForeignKey {
				name: "execution_task_settlements_tenants_fkey".to_string(),
				columns: vec!["tenant".to_string()],
				referenced_table: "tenants".to_string(),
				referenced_columns: vec!["name".to_string()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "core_live_previews".to_string(),
			constraint: Constraint::EnumDomain {
				name: "core_live_previews_state_model_enum_check".to_string(),
				column: "state".to_string(),
				domain: FieldDomain::Enum {
					repr: ModelEnumRepr::String,
					values: vec![
						ModelEnumValue::String("running".to_string()),
						ModelEnumValue::String("stale".to_string()),
						ModelEnumValue::String("starting".to_string()),
						ModelEnumValue::String("stopped".to_string())
					],
				},
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "drive_job_staging".to_string(),
			constraint: Constraint::EnumDomain {
				name: "drive_job_staging_state_model_enum_check".to_string(),
				column: "state".to_string(),
				domain: FieldDomain::Enum {
					repr: ModelEnumRepr::String,
					values: vec![
						ModelEnumValue::String("reserved".to_string()),
						ModelEnumValue::String("uploaded".to_string())
					],
				},
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "drive_jobs".to_string(),
			constraint: Constraint::EnumDomain {
				name: "drive_jobs_state_model_enum_check".to_string(),
				column: "state".to_string(),
				domain: FieldDomain::Enum {
					repr: ModelEnumRepr::String,
					values: vec![
						ModelEnumValue::String("awaiting_review".to_string()),
						ModelEnumValue::String("failed".to_string()),
						ModelEnumValue::String("finished".to_string()),
						ModelEnumValue::String("pending".to_string()),
						ModelEnumValue::String("superseded".to_string())
					],
				},
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "generation_history".to_string(),
			constraint: Constraint::EnumDomain {
				name: "generation_history_status_model_enum_check".to_string(),
				column: "status".to_string(),
				domain: FieldDomain::Enum {
					repr: ModelEnumRepr::String,
					values: vec![
						ModelEnumValue::String("ACTIVE".to_string()),
						ModelEnumValue::String("COMPLETED".to_string()),
						ModelEnumValue::String("DELETED".to_string()),
						ModelEnumValue::String("DENIED".to_string()),
						ModelEnumValue::String("EXPIRED".to_string()),
						ModelEnumValue::String("FAILED".to_string()),
						ModelEnumValue::String("PENDING_APPROVAL".to_string()),
						ModelEnumValue::String("QUEUED".to_string()),
						ModelEnumValue::String("STOPPED".to_string())
					],
				},
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "generation_remote_dispatches".to_string(),
			constraint: Constraint::EnumDomain {
				name: "generation_remote_dispatches_state_model_enum_check".to_string(),
				column: "state".to_string(),
				domain: FieldDomain::Enum {
					repr: ModelEnumRepr::String,
					values: vec![
						ModelEnumValue::String("ABORTED".to_string()),
						ModelEnumValue::String("DISPATCHED".to_string()),
						ModelEnumValue::String("PREPARING".to_string()),
						ModelEnumValue::String("SETTLED".to_string())
					],
				},
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "generation_remote_usage".to_string(),
			constraint: Constraint::EnumDomain {
				name: "generation_remote_usage_state_model_enum_check".to_string(),
				column: "state".to_string(),
				domain: FieldDomain::Enum {
					repr: ModelEnumRepr::String,
					values: vec![
						ModelEnumValue::String("RELEASED".to_string()),
						ModelEnumValue::String("RESERVED".to_string()),
						ModelEnumValue::String("SETTLED".to_string())
					],
				},
			},
		})
		.add_dependency("execution", "0344_explicit_run_control_provenance")
		.atomic(true)
		.state_only(true)
}
