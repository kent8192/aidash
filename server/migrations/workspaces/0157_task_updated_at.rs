// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0157_task_updated_at", "workspaces")
		.add_dependency("workspaces", "0156_queue_limit_tombstones")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "tasks".into(),
			column: ColumnDefinition::new("updated_at", FieldType::TimestampTz),
			mysql_options: None,
		})
		// Reinhardt has no typed trigger DDL. Reopening a Task can change it
		// without a Task event, including when an older server writes the row.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0157_task_updated_at.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0157_task_updated_at.sql").into()),
		})
}
