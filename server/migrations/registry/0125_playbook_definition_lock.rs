// reinhardt-migration-source: 1
//! PostgreSQL requires UPDATE privileges for locking SELECTs. Reinhardt has no DDL
//! operation for SECURITY DEFINER, a pinned function search_path, or function bodies.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0125_playbook_definition_lock", "registry")
		.add_dependency("registry", "0123_playbook_draft_tool")
		.add_dependency("execution", "0285_gateway_row_locks")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0125_playbook_definition_lock.sql").into(),
			reverse_sql: Some(
				include_str!("sql/backward/0125_playbook_definition_lock.sql").into(),
			),
		})
}
