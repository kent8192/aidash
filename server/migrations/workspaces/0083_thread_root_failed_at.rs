// reinhardt-migration-source: 1
// #1271 decision 4: a conducted Thread closes only after its Root Task has
// *stayed* failed. Record the moment the Root entered failed on the Thread, so
// a recent failure never borrows the age of an older write. A reopen clears
// it, so the next failure starts a fresh 30 days. PostgreSQL triggers require
// SQL DDL.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0083_thread_root_failed_at", "workspaces")
		.add_dependency("workspaces", "0082_nested_threads_state")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "threads".into(),
			column: ColumnDefinition::new("root_failed_at", FieldType::TimestampTz),
			mysql_options: None,
		})
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0083_root_failed_at.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0083_root_failed_at.sql").into()),
		})
		// Existing failed Threads keep the failure time their history records,
		// so a deployment that already has them does not start every clock now.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0083_root_failed_at_backfill.sql").into(),
			reverse_sql: Some("".into()),
		})
}
