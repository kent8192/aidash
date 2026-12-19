// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0305_journal_maintenance", "execution")
		.add_dependency("execution", "0304_context_journals_state")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "run_context_journals".into(),
			column: ColumnDefinition::new("maintenance_at", FieldType::TimestampTz)
				.with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "run_context_journals".into(),
			column: ColumnDefinition::new("archive_failures", FieldType::Integer)
				.with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "run_context_journals".into(),
			column: ColumnDefinition::new("purge_pending", FieldType::Boolean).with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "run_context_journals".into(),
			column: ColumnDefinition::new("erasure_pending", FieldType::Boolean)
				.with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "run_context_journals".into(),
			name: "journal_maintenance_due".into(),
			columns: vec!["maintenance_at".into(), "run_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some(
				"journal_state IN ('Closed','Archived') OR purge_pending OR erasure_pending".into(),
			),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
}
