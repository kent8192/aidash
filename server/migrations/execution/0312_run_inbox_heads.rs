// reinhardt-migration-source: 1
// #1847: a Run's inbox gets a head row, so admitting an input locks that row
// instead of the Run row the Run's worker writes at every step.
// The tenant-scoped foreign key and row level security need RunSQL (see the
// SQL file).
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0312_run_inbox_heads", "execution")
		.add_dependency("execution", "0311_run_leases")
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "run_inbox_heads".into(),
			columns: vec![
				ColumnDefinition::new("run_id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
			],
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0312_run_inbox_heads.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0312_run_inbox_heads.sql").into()),
		})
}
