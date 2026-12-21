// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;
pub(super) fn migration() -> Migration {
	Migration::new("0077_memory_lookup", "knowledge")
		.add_dependency("knowledge", "0076_memory_documents_state")
		.add_dependency("execution", "0150_task_executions")
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "memory_document_reads".into(),
			columns: vec![
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("run_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("document_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("revision", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("scope", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("provenance", FieldType::Jsonb).with_not_null(true),
			],
			constraints: vec![
				Constraint::PrimaryKey {
					name: "memory_document_reads_pkey".into(),
					columns: vec![
						"tenant".into(),
						"run_id".into(),
						"document_id".into(),
						"revision".into(),
					],
				},
				Constraint::ForeignKey {
					name: "memory_document_reads_tenant_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "memory_document_reads_run_id_fkey".into(),
					columns: vec!["tenant".into(), "run_id".into()],
					referenced_table: "task_executions".into(),
					referenced_columns: vec!["tenant".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateTable {
			name: "memory_remote_document_reads".into(),
			columns: vec![
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("grant_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("document_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("revision", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("scope", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("provenance", FieldType::Jsonb).with_not_null(true),
			],
			constraints: vec![
				Constraint::PrimaryKey {
					name: "memory_remote_document_reads_pkey".into(),
					columns: vec![
						"tenant".into(),
						"grant_id".into(),
						"document_id".into(),
						"revision".into(),
					],
				},
				Constraint::ForeignKey {
					name: "memory_remote_document_reads_tenant_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "memory_remote_document_reads_grant_id_fkey".into(),
					columns: vec!["tenant".into(), "grant_id".into()],
					referenced_table: "authorization_remote_grants".into(),
					referenced_columns: vec!["tenant".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateTable {
			name: "memory_synonyms".into(),
			columns: vec![
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("term", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("synonyms", FieldType::Array(Box::new(FieldType::Text)))
					.with_not_null(true),
			],
			constraints: vec![
				Constraint::PrimaryKey {
					name: "memory_synonyms_pkey".into(),
					columns: vec!["tenant".into(), "term".into()],
				},
				Constraint::ForeignKey {
					name: "memory_synonyms_tenant_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		// Reinhardt cannot express forced RLS or Tenant policies.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0077_memory_lookup.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0077_memory_lookup.sql").into()),
		})
}
