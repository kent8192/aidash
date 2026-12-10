// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0069_actual_model_usage", "knowledge")
		.add_dependency("knowledge", "0068_drive_index_files_state")
		.add_operation(Operation::DropColumn {
			table: "memory_model_attempts".into(),
			column: "reserved_tokens".into(),
			old_definition: Some(ColumnDefinition::new(
				"reserved_tokens",
				FieldType::BigInteger,
			)),
		})
		.add_operation(Operation::DropColumn {
			table: "memory_model_attempts".into(),
			column: "reserved_cost_micros".into(),
			old_definition: Some(ColumnDefinition::new(
				"reserved_cost_micros",
				FieldType::BigInteger,
			)),
		})
		.atomic(true)
}
