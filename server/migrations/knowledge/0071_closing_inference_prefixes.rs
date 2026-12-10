// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0071_closing_inference_prefixes", "knowledge")
		.atomic(true)
		.database_only(true)
		.add_dependency("knowledge", "0070_memory_learning_enrollments")
		.add_dependency("execution", "0014_inference_progress")
		.add_operation(Operation::CreateTable {
			name: "memory_closing_prefixes".into(),
			columns: vec![
				ColumnDefinition::new("run_id", FieldType::Uuid).with_not_null(true).with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("attempt_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("attempt_sequence", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("request", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("expires_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "memory_closing_prefixes_tenant_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "memory_closing_prefixes_attempt_fkey".into(),
					columns: vec!["tenant".into(), "attempt_id".into()],
					referenced_table: "inference_attempts".into(),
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
		.add_operation(Operation::CreateNamedIndex {
			table: "memory_closing_prefixes".into(),
			name: "memory_closing_prefixes_expiry".into(),
			columns: vec!["expires_at".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// Reinhardt has no operations for forced PostgreSQL row-level security.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0071_closing_inference_prefixes.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0071_closing_inference_prefixes.sql").into()),
		})
}
