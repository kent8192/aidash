// reinhardt-migration-source: 1
// PostgreSQL validator functions require DDL beyond the schema builder.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0145_deferred_exposure", "registry")
		.add_dependency("registry", "0144_model_family")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0145_deferred_exposure.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0145_deferred_exposure.sql").into()),
		})
}
