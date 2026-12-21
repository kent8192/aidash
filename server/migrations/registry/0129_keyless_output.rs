// reinhardt-migration-source: 1
//! ADR 0245: a Keyless model may leave the provider output maximum unknown.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0129_keyless_output", "registry")
		.add_dependency("registry", "0128_merge_topology_and_external_agent_descriptor")
		.atomic(true)
		.database_only(true)
		.add_operation(Operation::DropConstraintDefinition {
			table: "registry".into(),
			constraint: Constraint::Check {
				name: "registry_model_output_spec".into(),
				expression: "kind <> 'model' OR (NOT ((metadata -> 'config') ? 'max_output_tokens') AND COALESCE(metadata #> '{config,provider_max_output_tokens}', 'null'::jsonb) <> 'null'::jsonb)".into(),
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "registry".into(),
			constraint: Constraint::Check {
				name: "registry_model_output_spec".into(),
				expression: "kind <> 'model' OR (NOT ((metadata -> 'config') ? 'max_output_tokens') AND (COALESCE(metadata #>> '{config,provider}', '') = 'openai_compatible' OR COALESCE(metadata #> '{config,provider_max_output_tokens}', 'null'::jsonb) <> 'null'::jsonb))".into(),
			},
		})
		// PostgreSQL procedural guards are not representable by schema
		// expressions. Put this last so reversal refuses before restoring a
		// constraint that rejects stored Keyless models without the maximum.
		.add_operation(Operation::RunSQL {
			sql: "SELECT 1".into(),
			reverse_sql: Some(include_str!("sql/backward/0129_keyless_output.sql").into()),
		})
}
