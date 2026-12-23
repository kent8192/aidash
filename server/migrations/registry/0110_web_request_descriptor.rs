// reinhardt-migration-source: 1
// PostgreSQL validation function bodies have no typed operation.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0110_web_request_descriptor", "registry")
		.add_dependency("registry", "0109_preinstalled_integrations")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0110_web_request_descriptor.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0110_web_request_descriptor.sql").into()),
		})
}
