// reinhardt-migration-source: 1
// Follow-up to knowledge/0088_retire_legacy_hindsight (#1981, ADR 0242):
// backfill fail-closed `restricted_threads` on pre-retirement Personal sources
// and retroactively repair/withdraw legacy `memory_edit` rows whose Runs had
// direct or transitive Drive prefix read dependencies or missing Run evidence.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0090_repair_retired_memory_provenance", "knowledge")
		.add_dependency("knowledge", "0089_retire_legacy_hindsight_state")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0090_repair_retired_memory_provenance.sql").into(),
			// Provenance repair and withdrawal are data-integrity migrations.
			reverse_sql: Some("SELECT 1;".into()),
		})
}
