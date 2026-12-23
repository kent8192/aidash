// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0087_task_plan_revisions", "workspaces")
		.add_dependency("workspaces", "0086_duty_plan_waits")
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "task_plan_revisions".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid).with_primary_key(true).with_not_null(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("thread_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("snapshot", FieldType::Jsonb).with_not_null(true),
			],
			constraints: vec![Constraint::ForeignKey {
				name: "task_plan_revisions_thread_id_fkey".into(),
				columns: vec!["tenant".into(), "thread_id".into()],
				referenced_table: "threads".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			}],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		// PostgreSQL forced row-level security requires SQL.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0087_task_plan_revisions.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0087_task_plan_revisions.sql").into()),
		})
}
