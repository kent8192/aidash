// reinhardt-migration-source: 1
// Reinhardt does not express row policies; use the tenant policy template.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0144_script_tool_flows_rls", "registry")
		.add_dependency("registry", "0143_script_tool_flows")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0144_script_tool_flows_rls.sql").to_owned(),
			reverse_sql: Some(
				include_str!("sql/backward/0144_script_tool_flows_rls.sql").to_owned(),
			),
		})
}
