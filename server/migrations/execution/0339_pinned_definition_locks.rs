// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0339_pinned_definition_locks", "execution")
		.add_dependency("execution", "0338_staging_claims")
		.add_dependency("registry", "0125_playbook_definition_lock")
		.database_only(true)
		.atomic(true)
		// Raw DDL for a tenant-scoped row-lock function and its execution ACL.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0339_pinned_definition_locks.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0339_pinned_definition_locks.sql").into()),
		})
}
