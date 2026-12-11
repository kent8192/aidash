// reinhardt-migration-source: 1
//! Reinhardt has no operation for editing a catalog-derived JSONB CHECK.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0119_model_image_cap", "registry")
		.add_dependency("registry", "0118_external_agent_descriptor")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0119_model_image_cap.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0119_model_image_cap.sql").into()),
		})
}
