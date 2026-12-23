// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0086_duty_plan_waits", "workspaces")
		.add_dependency("workspaces", "0085_conducted_task_plan")
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "duty_plan_waits".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid).with_primary_key(true).with_not_null(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("thread_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("root_task_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("run_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("duty_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("trigger_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("requester", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("matches", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("condition", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("event_id", FieldType::Uuid),
				ColumnDefinition::new("released_at", FieldType::TimestampTz),
				ColumnDefinition::new("observation_only", FieldType::Boolean).with_not_null(true),
			],
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		// These named indexes use PostgreSQL-specific definitions.
		.add_operation(Operation::RunSQL {
			sql: "
CREATE INDEX duty_plan_waits_pending ON duty_plan_waits (tenant, duty_id, trigger_id) WHERE event_id IS NULL AND released_at IS NULL;
CREATE INDEX duty_plan_waits_receiving_card ON duty_plan_waits (tenant, thread_id);
".into(),
			reverse_sql: Some("
DROP INDEX duty_plan_waits_receiving_card;
DROP INDEX duty_plan_waits_pending;
".into()),
		})
		// PostgreSQL forced row-level security requires SQL.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0086_duty_plan_waits.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0086_duty_plan_waits.sql").into()),
		})
}
