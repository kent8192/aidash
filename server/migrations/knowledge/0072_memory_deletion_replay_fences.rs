// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0072_memory_deletion_replay_fences", "knowledge")
		.atomic(true)
		.database_only(true)
		.add_dependency("knowledge", "0071_closing_inference_prefixes")
		.add_operation(Operation::AddColumn {
			table: "memory_units".into(),
			column: ColumnDefinition::new("deleted_text_digest", FieldType::Text),
			mysql_options: None,
		})
}
