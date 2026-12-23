// reinhardt-migration-source: 1
// #1847 (ADR 0222): a Scratch Space's last use moves out of its row, so a
// Tool transaction that records a use no longer holds the Space. The
// tenant-scoped foreign key and row level security need RunSQL (see the SQL
// file).
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0146_scratch_space_heartbeats", "workspaces")
		.add_dependency("workspaces", "0145_drop_task_plan_node_stops")
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "scratch_space_heartbeats".into(),
			columns: vec![
				ColumnDefinition::new("space_id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("last_used_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0146_scratch_space_heartbeats.sql").into(),
			reverse_sql: Some(
				include_str!("sql/backward/0146_scratch_space_heartbeats.sql").into(),
			),
		})
}
