// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0078_saved_topology", "workspaces")
		.add_dependency("workspaces", "0077_nested_threads")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "threads".into(),
			column: ColumnDefinition::new("saved_topology", FieldType::Jsonb),
			mysql_options: None,
		})
}
