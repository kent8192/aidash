// reinhardt-migration-source: 1
// Stage 4 retirement of the legacy Hindsight Built-in Memory engine (ADR 0217, ADR 0218).
// The retired tables carry forced row policies, composite keys, PGroonga indexes,
// triggers, and gateway row-lock functions that typed DropTable cannot drop or
// reverse cleanly, so 0081 uses SQL and 0082 records the ORM model state.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0081_retire_legacy_hindsight", "knowledge")
		.add_dependency("knowledge", "0080_merge_wave2_knowledge")
		.add_dependency("execution", "0305_journal_maintenance")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0081_retire_legacy_hindsight.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0081_retire_legacy_hindsight.sql").into()),
		})
}
