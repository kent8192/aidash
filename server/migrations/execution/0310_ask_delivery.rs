// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0310_ask_delivery", "execution")
		.add_dependency("execution", "0309_merge_placement_and_cache")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "run_inputs".into(),
			column: ColumnDefinition::new("ask_delivery", FieldType::Jsonb),
			mysql_options: None,
		})
}
