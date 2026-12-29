// reinhardt-migration-source: 1
// The first Aidash migration. It refuses a database that another history used,
// then defines the scope functions every row policy calls (ADR 0281).
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0001_workspace_scope", "workspaces")
		.database_only(true)
		.atomic(true)
		// Reinhardt has no operation for functions or a conditional refusal.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0001_workspace_scope.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0001_workspace_scope.sql").into()),
		})
}
