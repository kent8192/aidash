// reinhardt-migration-source: 1
// Keep the resume a Home authorized for a Run on another Node, so a request
// repeated after a lost answer sends the same one again (ADR 0253, #1621).
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0186_remote_execution_resume", "identity")
		.add_dependency("identity", "0185_cache_placement")
		.add_operation(Operation::AddColumn {
			table: "authorization_remote_execution".into(),
			column: ColumnDefinition::new("resume", FieldType::Jsonb).with_not_null(false),
			mysql_options: None,
		})
		.atomic(true)
}
