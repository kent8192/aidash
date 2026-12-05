// reinhardt-migration-source: 1
// PostgreSQL validation function bodies have no typed operation.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0109_preinstalled_integrations", "registry")
		.add_dependency("registry", "0108_agent_resource_kind_state")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0109_preinstalled_integrations.sql").into(),
			reverse_sql: Some(
				include_str!("sql/backward/0109_preinstalled_integrations.sql").into(),
			),
		})
}
