// reinhardt-migration-source: 1
//! PostgreSQL validation function bodies require DDL.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0136_script_tools_descriptor", "registry")
		.add_dependency("registry", "0135_extraction_claims")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0136_script_tools_descriptor.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0136_script_tools_descriptor.sql").into()),
		})
}
