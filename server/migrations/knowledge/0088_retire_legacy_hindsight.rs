// reinhardt-migration-source: 1
// Stage 4 retirement of the legacy Hindsight Built-in Memory engine (ADR 0241, ADR 0242).
// The retired tables carry forced row policies, composite keys, PGroonga indexes,
// triggers, and gateway row-lock functions that typed DropTable cannot drop or
// reverse cleanly, and the stored rows of the retired engine are found by JSON keys, so 0088 uses SQL and 0089 records the ORM model state.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0088_retire_legacy_hindsight", "knowledge")
		.add_dependency("knowledge", "0087_memory_reconciliation_state")
		.add_dependency("execution", "0335_journal_maintenance")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0088_retire_legacy_hindsight.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0088_retire_legacy_hindsight.sql").into()),
		})
}
