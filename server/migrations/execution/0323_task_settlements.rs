// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

/// Task Settlements and External Effect Acknowledgements (ADR 0253, #2075).
///
/// There is no backfill, on purpose. Aidash is not deployed, and nothing stored
/// for an earlier end says which attempt it was, what it left unrecorded or why
/// it failed. A Task that failed before this migration has no settlement and
/// cannot be resumed; a person starts a new Task instead.
///
/// Every key starts with the Tenant: one database can hold both the Home and
/// the executing side of a Run, in different Tenants, and both name the same
/// attempt.
pub(super) fn migration() -> Migration {
	Migration::new("0323_task_settlements", "execution")
		.add_dependency("execution", "0322_merge_provider_usage")
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "execution_task_settlements".into(),
			columns: vec![
				ColumnDefinition::new("tenant", FieldType::Text)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("subject_kind", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("task_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("run_id", FieldType::Uuid),
				ColumnDefinition::new("attempt_id", FieldType::Uuid),
				ColumnDefinition::new("queue_name", FieldType::Text),
				ColumnDefinition::new("queue_item_id", FieldType::Text),
				ColumnDefinition::new("disposition_kind", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("retry_class", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("failure_public_code", FieldType::Text),
				ColumnDefinition::new("completion_message_id", FieldType::Uuid),
				ColumnDefinition::new("payload", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("settled_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("created_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "execution_task_settlements_tenants_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "execution_task_settlements_subject".into(),
					expression: "CASE subject_kind \
						WHEN 'run_attempt' THEN attempt_id IS NOT NULL AND run_id IS NOT NULL AND queue_name IS NULL AND queue_item_id IS NULL \
						WHEN 'task_attempt' THEN attempt_id IS NOT NULL AND run_id IS NULL AND queue_name IS NULL AND queue_item_id IS NULL \
						WHEN 'queue_item_attempt' THEN attempt_id IS NOT NULL AND run_id IS NULL AND queue_name IS NOT NULL AND queue_item_id IS NOT NULL \
						WHEN 'pre_start_termination' THEN attempt_id IS NULL AND run_id IS NULL AND (queue_name IS NULL) = (queue_item_id IS NULL) \
						ELSE false END"
						.into(),
				},
				Constraint::Check {
					name: "execution_task_settlements_disposition".into(),
					expression: "CASE \
						WHEN disposition_kind IN ('completed', 'could_not', 'goal_impossible') THEN subject_kind <> 'pre_start_termination' \
						WHEN disposition_kind IN ('budget_stop', 'orphaned_work') THEN subject_kind IN ('run_attempt', 'task_attempt') \
						WHEN disposition_kind = 'abandoned' THEN subject_kind = 'pre_start_termination' \
						ELSE disposition_kind IN ('cancelled', 'failed') END \
						AND (failure_public_code IS NOT NULL) = (disposition_kind = 'failed')"
						.into(),
				},
				Constraint::Check {
					name: "execution_task_settlements_retry_class".into(),
					expression: "retry_class IN ('same_goal_eligible', 'requires_goal_or_plan_change', 'requires_human', 'never')".into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateTable {
			name: "execution_external_effect_acknowledgements".into(),
			columns: vec![
				ColumnDefinition::new("tenant", FieldType::Text)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("invocation_id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("settlement_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("task_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("run_id", FieldType::Uuid),
				ColumnDefinition::new("acknowledged_by", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("note", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("acknowledged_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "execution_external_effect_acknowledgements_tenants_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "execution_external_effect_acknowledgements_settlement_fkey".into(),
					columns: vec!["tenant".into(), "settlement_id".into()],
					referenced_table: "execution_task_settlements".into(),
					referenced_columns: vec!["tenant".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		// Which Folds the Space Base of a Task Layer rests on, as a position in the
		// lineage log of workspaces 0155. An older Layer has none: its files keep no
		// Deliverable of the Space Base.
		.add_operation(Operation::AddColumn {
			table: "execution_task_layers".into(),
			column: ColumnDefinition::new("space_ancestor_seq", FieldType::BigInteger),
			mysql_options: None,
		})
		// Raw SQL exception: forced row security, Tenant policies, DESC and
		// partial unique indexes and the CURRENT_TIMESTAMP default have no typed
		// Reinhardt operation.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0323_task_settlements.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0323_task_settlements.sql").into()),
		})
}
