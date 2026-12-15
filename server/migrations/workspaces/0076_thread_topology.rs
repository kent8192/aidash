// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0076_thread_topology", "workspaces")
		.add_dependency("workspaces", "0075_thread_card_number_index")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "threads".into(),
			column: ColumnDefinition::new("topology", FieldType::Jsonb),
			mysql_options: None,
		})
}
