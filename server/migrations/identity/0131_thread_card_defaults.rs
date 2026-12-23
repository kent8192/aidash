// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0131_thread_card_defaults", "identity")
		.add_dependency("identity", "0130_goal_judge_model")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "tenant_execution_settings".into(),
			column: ColumnDefinition::new("archived_thread_retention_days", FieldType::Integer)
				.with_not_null(true)
				.with_default(Some("365".into())),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "nodes".into(),
			column: ColumnDefinition::new("last_card_number", FieldType::BigInteger)
				.with_not_null(true)
				.with_default(Some("0".into())),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "nodes".into(),
			column: ColumnDefinition::new("threads_node_readable", FieldType::Boolean)
				.with_not_null(true)
				.with_default(Some("false".into())),
			mysql_options: None,
		})
}
