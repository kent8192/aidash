// reinhardt-migration-source: 1
//! An extraction call remembers what its topic hints rest on.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0085_memory_hint_sources", "knowledge")
		.add_dependency("knowledge", "0084_memory_start_deliveries")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "memory_model_attempts".into(),
			column: ColumnDefinition::new("hint_sources", FieldType::Jsonb).with_not_null(false),
			mysql_options: None,
		})
}
