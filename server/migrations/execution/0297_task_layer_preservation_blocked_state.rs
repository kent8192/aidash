// reinhardt-migration-source: 1
// ORM state for TaskLayer.preservation_blocked (#1710).
// The column is created by 0296_task_layer_preservation_blocked.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0297_task_layer_preservation_blocked_state", "execution")
		.add_dependency("execution", "0296_task_layer_preservation_blocked")
		.state_only(true)
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "execution_task_layers".into(),
			column: ColumnDefinition::new("preservation_blocked", FieldType::Text)
				.with_not_null(false),
			mysql_options: None,
		})
}
