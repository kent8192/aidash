// reinhardt-migration-source: 1
// ModelConfig `compaction_threshold` (#1661, ADR 0125). Extending the key
// allowlist of the CURRENT catalog `registry_model_config` CHECK has no typed
// Reinhardt operation, so only that DDL lives in SQL assets. The value check is
// a typed operation.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0109_model_compaction_threshold", "registry")
		.add_dependency("registry", "0108_memory_query_descriptors")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0109_model_compaction_threshold.sql").into(),
			reverse_sql: Some(
				include_str!("sql/backward/0109_model_compaction_threshold.sql").into(),
			),
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "registry".into(),
			constraint: Constraint::Check {
				name: "registry_model_compaction_threshold".into(),
				expression: "kind <> 'model' OR CASE WHEN COALESCE(metadata #> '{config,compaction_threshold}', 'null'::jsonb) = 'null'::jsonb THEN true WHEN metadata #> '{config,compaction_threshold}' = '\"maximum\"'::jsonb THEN true WHEN jsonb_typeof(metadata #> '{config,compaction_threshold}') = 'number' AND (metadata #>> '{config,compaction_threshold}') ~ '^[1-9][0-9]*$' AND jsonb_typeof(metadata #> '{config,context_window}') = 'number' AND (metadata #>> '{config,context_window}') ~ '^(0|[1-9][0-9]*)$' THEN (metadata #>> '{config,compaction_threshold}')::numeric <= (metadata #>> '{config,context_window}')::numeric ELSE false END".into(),
			},
		})
}
