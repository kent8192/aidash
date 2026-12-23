// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0074_conducted_threads", "workspaces")
		.add_dependency("workspaces", "0074_task_outcome")
		.add_dependency("identity", "0131_thread_card_defaults")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "threads".into(),
			column: ColumnDefinition::new("conducted", FieldType::Boolean).with_not_null(true).with_default(Some("false".into())),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "threads".into(),
			column: ColumnDefinition::new("node_readable", FieldType::Boolean).with_not_null(true).with_default(Some("false".into())),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "threads".into(),
			column: ColumnDefinition::new("card_number", FieldType::BigInteger).with_not_null(true).with_default(Some("0".into())),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "threads".into(),
			column: ColumnDefinition::new("closed_at", FieldType::TimestampTz),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "threads".into(),
			column: ColumnDefinition::new("archived_at", FieldType::TimestampTz),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "threads".into(),
			column: ColumnDefinition::new("reference_snapshots", FieldType::Jsonb),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "messages".into(),
			column: ColumnDefinition::new("reopen_status", FieldType::Text),
			mysql_options: None,
		})
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0074_card_number_backfill.sql").into(),
			reverse_sql: Some("".into()),
		})
		// Reinhardt has no migration operation for a PostgreSQL trigger.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0074_thread_cards.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0074_thread_cards.sql").into()),
		})
}
