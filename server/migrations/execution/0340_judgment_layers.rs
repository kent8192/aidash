// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0340_judgment_layers", "execution")
		.add_dependency("execution", "0339_pinned_definition_locks")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "execution_task_layers".into(),
			column: ColumnDefinition::new("judgment_source", FieldType::Uuid),
			mysql_options: None,
		})
}
