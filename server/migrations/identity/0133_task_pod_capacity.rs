// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0133_task_pod_capacity", "identity")
		.add_dependency("identity", "0132_conductor_model")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "tenant_execution_settings".into(),
			column: ColumnDefinition::new("task_pod", FieldType::Jsonb),
			mysql_options: None,
		})
}
