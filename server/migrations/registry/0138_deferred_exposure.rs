// reinhardt-migration-source: 1
// PostgreSQL validator functions require DDL beyond the schema builder.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0138_deferred_exposure", "registry")
		.add_dependency("registry", "0137_retire_memory_providers_and_normalization")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0138_deferred_exposure.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0138_deferred_exposure.sql").into()),
		})
}
