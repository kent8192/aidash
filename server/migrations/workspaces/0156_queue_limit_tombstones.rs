// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0156_queue_limit_tombstones", "workspaces")
		.add_dependency("workspaces", "0155_deliverable_lineage_taint")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "thread_queue_limits".into(),
			column: ColumnDefinition::new("cleared", FieldType::Boolean)
				.with_not_null(true)
				.with_default(Some("false".into())),
			mysql_options: None,
		})
		// Reversal starts here, while `cleared` still tells the rows apart. The
		// table forces row security, and only raw SQL can open Deployment Scope.
		.add_operation(Operation::RunSQL {
			sql: "SELECT 1".into(),
			reverse_sql: Some(
				include_str!("sql/backward/0156_queue_limit_tombstones.sql").into(),
			),
		})
}
