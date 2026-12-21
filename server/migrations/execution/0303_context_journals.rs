// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0303_context_journals", "execution")
		.add_dependency("execution", "0302_egress_credential_relations")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "run_context_journals".into(),
			columns: vec![
				ColumnDefinition::new("run_id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("journal_state", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("extraction_outcome", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("last_seq", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("closed_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("grace_until", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("hard_ttl_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("archived_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("archive_location", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("archive_digest", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("archive_bytes", FieldType::BigInteger).with_not_null(false),
				ColumnDefinition::new("expired_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("erased_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("provider_activity_summary", FieldType::Jsonb)
					.with_not_null(false),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "run_context_journals_tenant_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "run_context_journals_run_fkey".into(),
					columns: vec!["tenant".into(), "run_id".into()],
					referenced_table: "task_executions".into(),
					referenced_columns: vec!["tenant".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::Restrict,
					deferrable: None,
				},
				Constraint::Check {
					name: "run_context_journals_state".into(),
					expression: "journal_state IN ('Active','Closed','Archived','Expired','Erased') AND last_seq >= 0 AND archive_bytes >= 0".into(),
				},
				Constraint::Check {
					name: "run_context_journals_extraction".into(),
					expression: "extraction_outcome IN ('pending','not_applicable','partial','complete_empty','complete','unextracted_expired')".into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		// PostgreSQL forced RLS and transition triggers have no typed Reinhardt DDL.
		// Install triggers before the Query-generated backfill to fence concurrent writers.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0303_context_journals.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0303_context_journals.sql").into()),
		})
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0303_journal_triggers.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0303_journal_triggers.sql").into()),
		})
		// Reversal drops the table and its backfilled rows.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0303_journal_backfill.sql").into(),
			reverse_sql: Some("".into()),
		})
}
