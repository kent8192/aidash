// reinhardt-migration-source: 1
//! The Home fixes once which index rows the Run of a grant got at its start.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0084_memory_start_deliveries", "knowledge")
		.add_dependency("knowledge", "0083_memory_verification")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "memory_remote_read_gates".into(),
			column: ColumnDefinition::new("start_delivery", FieldType::Jsonb).with_not_null(false),
			mysql_options: None,
		})
}
