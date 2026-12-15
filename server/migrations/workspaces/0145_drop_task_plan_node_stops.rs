// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0145_drop_task_plan_node_stops", "workspaces")
		.add_dependency("workspaces", "0144_thread_card_relation")
		.database_only(true)
		.atomic(true)
		// Reinhardt has no typed operation for PostgreSQL row-level security policies,
		// and 0089_task_plan_node_stops was database_only so rollback recreates it here.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0145_drop_task_plan_node_stops.sql").into(),
			reverse_sql: Some(
				include_str!("sql/backward/0145_drop_task_plan_node_stops.sql").into(),
			),
		})
		.add_operation(Operation::DropTable {
			name: "task_plan_node_stops".into(),
		})
}
