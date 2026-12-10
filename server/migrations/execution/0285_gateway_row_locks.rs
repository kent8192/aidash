// reinhardt-migration-source: 1
// PostgreSQL requires UPDATE privileges for locking SELECTs. Reinhardt has no DDL
// operation for SECURITY DEFINER, a pinned function search_path, or execution ACLs.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0285_gateway_row_locks", "execution")
		.add_dependency("execution", "0284_workload_egress_credentials")
		.atomic(true)
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0285_gateway_row_locks.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0285_gateway_row_locks.sql").into()),
		})
}
