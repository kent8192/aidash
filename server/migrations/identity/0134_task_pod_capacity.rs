// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0134_task_pod_capacity", "identity")
		.add_dependency("identity", "0133_disabled_preinstalled_tools")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "tenant_execution_settings".into(),
			column: ColumnDefinition::new("task_pod", FieldType::Jsonb),
			mysql_options: None,
		})
}
