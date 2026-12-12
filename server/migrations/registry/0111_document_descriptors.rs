// reinhardt-migration-source: 1
// PostgreSQL validation function bodies have no typed operation.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0111_document_descriptors", "registry")
		.add_dependency("registry", "0110_web_request_descriptor")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0111_document_descriptors.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0111_document_descriptors.sql").into()),
		})
}
