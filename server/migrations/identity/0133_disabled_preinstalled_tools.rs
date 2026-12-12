// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0133_disabled_preinstalled_tools", "identity")
		.add_dependency("identity", "0132_conductor_model")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "tenant_execution_settings".into(),
			column: ColumnDefinition::new("disabled_preinstalled_tools", FieldType::Jsonb),
			mysql_options: None,
		})
}
