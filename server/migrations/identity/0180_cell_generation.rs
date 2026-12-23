// reinhardt-migration-source: 1
// A Cell pair can recur. Only a claim on the current generation may switch it.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0180_cell_generation", "identity")
		.add_dependency("identity", "0179_cell_node_copies")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "node_names".into(),
			column: ColumnDefinition::new("cell_generation", FieldType::BigInteger)
				.with_not_null(true)
				.with_default(Some("0".into())),
			mysql_options: None,
		})
}
