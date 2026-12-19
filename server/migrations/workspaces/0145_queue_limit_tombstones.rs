// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0145_queue_limit_tombstones", "workspaces")
		.add_dependency("workspaces", "0144_thread_card_relation")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "thread_queue_limits".into(),
			column: ColumnDefinition::new("cleared", FieldType::Boolean)
				.with_not_null(true)
				.with_default(Some("false".into())),
			mysql_options: None,
		})
}
