// reinhardt-migration-source: 1
// The two questions a signed-in person asks before any Workspace is chosen:
// which Workspaces are mine, and which one does this invitation open.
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
