// reinhardt-migration-source: 1
// When a Task began waiting for room for its Task Pod (#1384 decision 11). A
// tool call that has waited longer than the Deployment's limit ends with
// TASK_CAPACITY_EXHAUSTED; the row goes once the Task is placed. No ORM model
// maps this table, so the migration is database-only.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0249_task_capacity_waits", "execution")
		.add_dependency("execution", "0248_task_layer_release")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "execution_task_capacity_waits".into(),
			columns: vec![
				ColumnDefinition::new("task_id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("since", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("reason", FieldType::Text).with_not_null(true),
			],
			constraints: vec![Constraint::ForeignKey {
				name: "execution_task_capacity_waits_task_fk".into(),
				columns: vec!["tenant".into(), "task_id".into()],
				referenced_table: "tasks".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			}],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		// Forced RLS requires PostgreSQL DDL.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0249_task_capacity_waits.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0249_task_capacity_waits.sql").into()),
		})
}
