// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0084_conducted_task_plan", "workspaces")
		.add_dependency("workspaces", "0082_nested_threads_state")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "threads".into(),
			column: ColumnDefinition::new("task_plan", FieldType::Jsonb),
			mysql_options: None,
		})
}
