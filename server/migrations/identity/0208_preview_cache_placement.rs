// reinhardt-migration-source: 1
// PostgreSQL function ACLs have no typed migration operation.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0208_preview_cache_placement", "identity")
		.add_dependency("identity", "0207_read_recheck_indexes")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0208_preview_cache_placement.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0208_preview_cache_placement.sql").into()),
		})
}
