// reinhardt-migration-source: 1
//! Reinhardt cannot express PostgreSQL validation function bodies.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0110_external_agent_descriptor", "registry")
		.add_dependency("registry", "0109_model_compaction_threshold")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0110_external_agent_descriptor.sql").into(),
			reverse_sql: Some(
				include_str!("sql/backward/0110_external_agent_descriptor.sql").into(),
			),
		})
}
