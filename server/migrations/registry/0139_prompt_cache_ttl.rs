// reinhardt-migration-source: 1
//! PostgreSQL validation function bodies require DDL (ADR 0267).
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0139_prompt_cache_ttl", "registry")
		.add_dependency("registry", "0138_retire_exposure_budgets_and_unload")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0139_prompt_cache_ttl.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0139_prompt_cache_ttl.sql").into()),
		})
}
