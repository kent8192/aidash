// reinhardt-migration-source: 1
// PostgreSQL requires UPDATE privileges for locking SELECTs. Reinhardt has no DDL
// operation for SECURITY DEFINER, a pinned function search_path, or execution ACLs.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0290_remote_preview_read_locks", "execution")
		.add_dependency("execution", "0289_journal_and_egress_constraint_state")
		.atomic(true)
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0290_remote_preview_read_locks.sql").into(),
			reverse_sql: Some(
				include_str!("sql/backward/0290_remote_preview_read_locks.sql").into(),
			),
		})
}
