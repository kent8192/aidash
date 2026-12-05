// reinhardt-migration-source: 1
// Existing facts, including restored historical rows, retain their old
// audience. Only admission of a new Unit explicitly enables request scope.
use reinhardt::db::migrations::prelude::*;
pub(super) fn migration() -> Migration {
	Migration::new("0069_memory_request_scope", "knowledge")
		.add_dependency("knowledge", "0069_actual_model_usage")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "memory_units".into(),
			column: ColumnDefinition::new("request_scoped", FieldType::Boolean)
				.with_not_null(true)
				.with_default(Some("false".into())),
			mysql_options: None,
		})
}
