// reinhardt-migration-source: 1
//! PostgreSQL validation function bodies require DDL.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0110_task_plan_tools", "registry")
		.add_dependency("registry", "0108_agent_resource_kind_state")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0110_task_plan_tools.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0110_task_plan_tools.sql").into()),
		})
}
