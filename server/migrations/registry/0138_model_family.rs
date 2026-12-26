// reinhardt-migration-source: 1
//! ADR 0270: allow optional `model_family` on Keyless (`openai_compatible`) models.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0138_model_family", "registry")
		.add_dependency("registry", "0137_retire_memory_providers_and_normalization")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0138_model_family.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0138_model_family.sql").into()),
		})
}
