// reinhardt-migration-source: 1
// Follow-up to registry/0136_retire_memory_tools (#1981, ADR 0241): remove
// retired non-Built-in Memory Provider bindings while keeping conversation and
// semantic automatic-context bindings (`schema_version`) and Built-in Memory
// (`aidash.memory@1.0.0`), and clear stale `binding_normalization` metadata on
// rewritten Agents.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0137_retire_memory_providers_and_normalization", "registry")
		.add_dependency("registry", "0136_retire_memory_tools")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0137_retire_memory_providers_and_normalization.sql")
				.into(),
			// Removed legacy provider bindings cannot be restored once retired.
			reverse_sql: Some("SELECT 1;".into()),
		})
}
