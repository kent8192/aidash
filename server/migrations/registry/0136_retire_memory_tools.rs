// reinhardt-migration-source: 1
// Saved Agent definitions follow the retirement of the legacy Built-in Memory
// tools (ADR 0241, #1981).
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0136_retire_memory_tools", "registry")
		.add_dependency("registry", "0135_extraction_claims")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0136_retire_memory_tools.sql").into(),
			// The rewritten definitions are also valid before this migration, and
			// the removed names are not kept anywhere to restore them from.
			reverse_sql: Some("SELECT 1;".into()),
		})
}
