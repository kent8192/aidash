// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0089_task_plan_node_stops", "workspaces")
		.add_dependency("workspaces", "0088_node_handoff_cards")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "task_plan_node_stops".into(),
			columns: vec![
				ColumnDefinition::new("task_id", FieldType::Uuid).with_primary_key(true).with_not_null(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("card_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("conductor_run_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("retry_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("confirmed_at", FieldType::TimestampTz),
			],
			// Enqueueing does not lock the child Task. Result settlement can
			// hold that Task while it writes the team's Card.
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		// These named indexes use PostgreSQL-specific definitions.
		.add_operation(Operation::RunSQL {
			sql: "
CREATE INDEX task_plan_node_stops_due ON task_plan_node_stops (retry_at, task_id) WHERE confirmed_at IS NULL;
".into(),
			reverse_sql: Some("
DROP INDEX task_plan_node_stops_due;
".into()),
		})
		// PostgreSQL forced row-level security requires SQL.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0089_task_plan_node_stops.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0089_task_plan_node_stops.sql").into()),
		})
}
