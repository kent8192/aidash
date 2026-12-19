// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	// PostgreSQL row triggers serialize late publications with erasure.
	// Reinhardt has no typed operation for cross-table trigger functions.
	Migration::new("0077_journal_erasure_fences", "knowledge")
		.add_dependency("knowledge", "0076_memory_documents_state")
		.add_dependency("execution", "0305_journal_maintenance")
		.atomic(true)
		.database_only(true)
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0077_journal_erasure_fences.sql").to_owned(),
			reverse_sql: Some(
				include_str!("sql/backward/0077_journal_erasure_fences.sql").to_owned(),
			),
		})
}
