// reinhardt-migration-source: 1
//! PostgreSQL validation function bodies require DDL.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0116_team_stop_tool", "registry")
		.add_dependency("registry", "0115_external_agent_kind_state")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0116_team_stop_tool.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0116_team_stop_tool.sql").into()),
		})
}
