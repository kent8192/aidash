// reinhardt-migration-source: 1
//! ADR 0270: allow optional `model_family` on Keyless (`openai_compatible`) models.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0140_model_family", "registry")
		.add_dependency("registry", "0139_prompt_cache_ttl")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0140_model_family.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0140_model_family.sql").into()),
		})
}
