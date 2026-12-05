// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0083_duty_scratch_space", "workspaces")
		.add_dependency("workspaces", "0082_nested_threads_state")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "duties".into(),
			column: ColumnDefinition::new("scratch_space_id", FieldType::Uuid),
			mysql_options: None,
		})
}
