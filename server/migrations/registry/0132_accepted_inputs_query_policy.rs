// reinhardt-migration-source: 1
//! Context Source declarations stop accepting the retired `task-inputs@1` Query
//! Policy (ADR 0249, #2135). PostgreSQL function bodies have no typed migration
//! operation, so the replacement lives in SQL assets.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0132_accepted_inputs_query_policy", "registry")
		.add_dependency("registry", "0131_merge_registry_tools_and_keyless_output")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0132_accepted_inputs_query_policy.sql").into(),
			reverse_sql: Some(
				include_str!("sql/backward/0132_accepted_inputs_query_policy.sql").into(),
			),
		})
}
