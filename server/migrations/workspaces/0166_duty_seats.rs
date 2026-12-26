// reinhardt-migration-source: 1
// The Duties a Topology document holds (#1659, ADR 0266): which Duty stands for
// each entry, and when the Thread stops needing it. A wait a document writes keeps
// the last event recorded before it, since only later ones answer it, and takes the ones
// that were delivered while the document was being applied once.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0166_duty_seats", "workspaces")
		.add_dependency("workspaces", "0165_duty_conductor_state")
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "duty_seats".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_primary_key(true)
					.with_not_null(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("thread_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("task_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("root_task_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("name", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("duty_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("standing", FieldType::Boolean).with_not_null(true),
				ColumnDefinition::new("send_result", FieldType::Boolean).with_not_null(true),
				ColumnDefinition::new("wait_id", FieldType::Uuid),
				ColumnDefinition::new("created_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("ended_at", FieldType::TimestampTz),
				ColumnDefinition::new("settled_at", FieldType::TimestampTz),
			],
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::AddColumn {
			table: "duty_plan_waits".into(),
			column: ColumnDefinition::new("after_seq", FieldType::BigInteger),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "duty_plan_waits".into(),
			column: ColumnDefinition::new("caught_up_at", FieldType::TimestampTz),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "duty_events".into(),
			column: ColumnDefinition::new("observed_at", FieldType::TimestampTz),
			mysql_options: None,
		})
}
