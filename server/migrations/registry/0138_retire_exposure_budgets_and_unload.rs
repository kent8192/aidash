// reinhardt-migration-source: 1
// Retires deferred exposure byte budgets (`metadata_bytes`, `schema_bytes`,
// `skill_bytes`) and `capability_unload` (ADR 0272, #2299). PostgreSQL
// validation functions and JSONB rewrites with ordinality have no typed
// Reinhardt operations.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0138_retire_exposure_budgets_and_unload", "registry")
		.add_dependency("registry", "0137_retire_memory_providers_and_normalization")
		.add_operation(Operation::AddColumn {
			table: "registry".into(),
			column: ColumnDefinition::new("pre_0138_metadata", FieldType::Jsonb)
				.with_not_null(false),
			mysql_options: None,
		})
		.atomic(true)
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0138_retire_exposure_budgets_and_unload.sql").into(),
			reverse_sql: Some(
				include_str!("sql/backward/0138_retire_exposure_budgets_and_unload.sql").into(),
			),
		})
}
