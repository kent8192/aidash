// reinhardt-migration-source: 1
// #2016 (ADR on Card Writer and leased settlement, section 4): name each claim of
// a Reference Document extraction, so that a worker can tell its own claim from a
// later one after a lapse, a cancellation or a lost COMMIT reply.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0134_extraction_claims", "registry")
		.add_dependency(
			"registry",
			"0128_merge_topology_and_external_agent_descriptor",
		)
		.add_operation(Operation::AddColumn {
			table: "agent_knowledge_extractions".into(),
			column: ColumnDefinition::new("claim_id", FieldType::Uuid).with_not_null(false),
			mysql_options: None,
		})
		.atomic(true)
}
