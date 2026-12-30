// reinhardt-migration-source: 1
// AuthorizationRunRead::for_run also runs outside the state preload. It
// has only a Run ID, so it cannot seek the tenant-first key from 0193.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0348_drive_reads_by_run", "execution")
		.add_dependency("execution", "0347_runner_journal_schema")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::CreateNamedIndex {
			table: "drive_run_reads".into(),
			name: "drive_run_reads_run_idx".into(),
			columns: vec!["run_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
}
