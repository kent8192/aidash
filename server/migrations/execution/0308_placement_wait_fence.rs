// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0308_placement_wait_fence", "execution")
		.add_dependency("execution", "0307_placement_wait_indexes")
		.database_only(true)
		.atomic(true)
		// PostgreSQL trigger DDL and reverse-only validation under forced RLS
		// cannot be expressed as reversible Reinhardt schema operations.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0308_placement_wait_fence.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0308_placement_wait_fence.sql").into()),
		})
}
