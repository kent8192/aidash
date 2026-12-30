// reinhardt-migration-source: 1
// What has to be asked before its scope can be chosen: which Tenants are mine, which
// Workspaces of this one can I open, which Tenant does this invitation or this
// Workspace belong to.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0003_workspace_lookups", "workspaces")
		.add_dependency("workspaces", "0002_workspaces")
		.database_only(true)
		.atomic(true)
		// Reinhardt has no operation for functions.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0003_workspace_lookups.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0003_workspace_lookups.sql").into()),
		})
}
