// reinhardt-migration-source: 1
// An ended Task Layer's volume is deleted once its prune checkpoint is saved
// (#1384 decision 6); `released_at` records when.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0244_task_layer_release", "execution")
		.add_dependency("execution", "0243_task_layer_sources")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "execution_task_layers".into(),
			column: ColumnDefinition::new("released_at", FieldType::TimestampTz),
			mysql_options: None,
		})
}
