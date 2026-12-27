// reinhardt-migration-source: 1
// PostgreSQL validator functions require DDL beyond the schema builder.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0140_deferred_exposure", "registry")
		.add_dependency("registry", "0139_prompt_cache_ttl")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0140_deferred_exposure.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0140_deferred_exposure.sql").into()),
		})
}
