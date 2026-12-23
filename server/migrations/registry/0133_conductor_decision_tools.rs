// reinhardt-migration-source: 1
//! PostgreSQL validation function bodies require DDL.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0133_conductor_decision_tools", "registry")
		.add_dependency("registry", "0132_accepted_inputs_query_policy")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0133_conductor_decision_tools.sql").into(),
			reverse_sql: Some(
				include_str!("sql/backward/0133_conductor_decision_tools.sql").into(),
			),
		})
}
