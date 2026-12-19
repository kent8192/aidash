// reinhardt-migration-source: 1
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
}
