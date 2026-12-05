// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0089_nested_task_plan_threads", "workspaces")
		.add_dependency("workspaces", "0088_task_plan_node_stops")
		.atomic(true)
		// Reinhardt has no typed operation for PostgreSQL triggers or functions.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0089_nested_task_plan_threads.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0089_nested_task_plan_threads.sql").into()),
		})
}
