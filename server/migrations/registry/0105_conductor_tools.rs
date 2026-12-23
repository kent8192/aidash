// reinhardt-migration-source: 1
// Raw SQL is DDL only: PostgreSQL validation function bodies have no typed operation.
// Admit the explicitly bound Conductor tools (#1272).
use reinhardt::db::migrations::prelude::*;
pub(super) fn migration() -> Migration {
	Migration::new("0105_conductor_tools", "registry")
		.add_dependency("registry", "0105_task_outcome_tool")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0105_conductor_tools.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0105_conductor_tools.sql").into()),
		})
}
