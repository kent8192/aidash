// reinhardt-migration-source: 1
// Maintenance state of Context Journals (ADR 0243, #1972), and the staging
// purpose under which an archive is uploaded (ADR 0255).
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0335_journal_maintenance", "execution")
		.add_dependency("execution", "0334_drive_job_staging_state")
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
		// Finds whether a journal still names a blob, for the blob collection.
		.add_operation(Operation::CreateNamedIndex {
			table: "run_context_journals".into(),
			name: "journal_archive_digest".into(),
			columns: vec!["tenant".into(), "archive_digest".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("archive_digest IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::DropConstraintDefinition {
			table: "core_blob_uploads".into(),
			constraint: Constraint::Check {
				name: "core_blob_uploads_purpose".into(),
				expression: "purpose IN ('object', 'tus', 'snapshot', 'checkpoint_tree', 'fold', \
					'stint_rebase', 'space_base', 'drive_job')"
					.into(),
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "core_blob_uploads".into(),
			constraint: Constraint::Check {
				name: "core_blob_uploads_purpose".into(),
				expression: "purpose IN ('object', 'tus', 'snapshot', 'checkpoint_tree', 'fold', \
					'stint_rebase', 'space_base', 'drive_job', \
					'journal_archive')"
					.into(),
			},
		})
}
