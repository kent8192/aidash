// reinhardt-migration-source: 1
//! PostgreSQL validation function bodies require DDL.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0118_external_agent_descriptor", "registry")
		.add_dependency("registry", "0117_merge_topology_and_memory_queries")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0118_external_agent_descriptor.sql").into(),
			reverse_sql: Some(
				include_str!("sql/backward/0118_external_agent_descriptor.sql").into(),
			),
		})
}
