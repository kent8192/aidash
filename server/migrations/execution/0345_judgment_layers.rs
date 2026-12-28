// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0345_judgment_layers", "execution")
		.add_dependency("execution", "0344_explicit_run_control_provenance")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "execution_task_layers".into(),
			column: ColumnDefinition::new("judgment_source", FieldType::Uuid),
			mysql_options: None,
		})
}
