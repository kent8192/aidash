// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0349_judgment_layers", "execution")
		.add_dependency("execution", "0348_drive_reads_by_run")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "execution_task_layers".into(),
			column: ColumnDefinition::new("judgment_source", FieldType::Uuid),
			mysql_options: None,
		})
}
