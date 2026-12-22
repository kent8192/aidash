// reinhardt-migration-source: 1
// #2016 PR 5 (ADR 0232): persist explicit wake classification (`wake_kind`)
// and effective `next_wake_at` on `task_executions`, backfill existing rows,
// maintain them via trigger, complete producer wake-eligibility triggers across
// every WaitingState condition, and add index-backed partial/composite indexes
// for Phase 1 READ ONLY candidate discovery.
// Raw SQL handles DDL Reinhardt cannot express: CHECK constraint, partial and
// expression indexes, PL/pgSQL helper/trigger functions, and backfill.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0328_activation_wake_schedule", "execution")
		.add_dependency("execution", "0327_conductor_request_ledgers")
		// The wake of a waiting Run reads the Duty events it can still answer.
		.add_dependency("workspaces", "0086_duty_plan_waits")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "task_executions".into(),
			column: ColumnDefinition::new("wake_kind", FieldType::Text)
				.with_not_null(true)
				.with_default(Some("'immediate'".to_owned())),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "task_executions".into(),
			column: ColumnDefinition::new("next_wake_at", FieldType::TimestampTz),
			mysql_options: None,
		})
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0328_activation_wake_schedule.sql").into(),
			reverse_sql: Some(
				include_str!("sql/backward/0328_activation_wake_schedule.sql").into(),
			),
		})
}
