// reinhardt-migration-source: 1
//! Reinhardt cannot express PostgreSQL validation function bodies.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0108_memory_query_descriptors", "registry")
		.add_dependency("registry", "0107_reply_room_state")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0108_memory_query_descriptors.sql").into(),
			reverse_sql: Some(
				include_str!("sql/backward/0108_memory_query_descriptors.sql").into(),
			),
		})
}
