// reinhardt-migration-source: 1
// Placement belongs to the permanent name claims and is read independently
// of the Tenant and Node API models. Existing and new claims start in the
// installation's original database.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0156_cell_directory", "identity")
		.add_dependency("identity", "0135_topology_max_rounds")
		.atomic(true)
		.database_only(true)
		.add_operation(Operation::AddColumn {
			table: "tenants".into(),
			column: ColumnDefinition::new("home_cell", FieldType::Text)
				.with_not_null(true)
				.with_default(Some("'default'".into())),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "node_names".into(),
			column: ColumnDefinition::new("cell", FieldType::Text)
				.with_not_null(true)
				.with_default(Some("'default'".into())),
			mysql_options: None,
		})
}
