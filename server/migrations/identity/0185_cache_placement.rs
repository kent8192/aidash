// reinhardt-migration-source: 1
// PostgreSQL SECURITY DEFINER functions and their ACLs have no typed migration operation.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0185_cache_placement", "identity")
		.add_dependency("identity", "0184_merge_decisions_and_inputs")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0185_cache_placement.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0185_cache_placement.sql").into()),
		})
}
