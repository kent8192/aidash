// reinhardt-migration-source: 1
//! PostgreSQL validation function bodies require DDL.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0129_internal_preinstalled_tools", "registry")
		.add_dependency(
			"registry",
			"0128_merge_topology_and_external_agent_descriptor",
		)
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0129_internal_preinstalled_tools.sql").into(),
			reverse_sql: Some(
				include_str!("sql/backward/0129_internal_preinstalled_tools.sql").into(),
			),
		})
}
