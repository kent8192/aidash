// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0075_embedding_attempts", "knowledge")
		.add_dependency("knowledge", "0074_merge_topology_and_model_relations")
		.atomic(true)
		.database_only(true)
		.add_operation(Operation::CreateTable {
			name: "embedding_attempts".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("build", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("portion", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("source", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("source_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("source_revision", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("digest", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("ordinal", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("target", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("origin", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("head", FieldType::Boolean).with_not_null(true),
				ColumnDefinition::new("approval", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("state", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("started_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("decision", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("decided_by", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("decided_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("vector", FieldType::Jsonb).with_not_null(false),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "embedding_attempts_tenant_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "embedding_attempts".into(),
			name: "embedding_attempt_head".into(),
			columns: vec!["tenant".into(), "portion".into()],
			unique: true,
			index_type: Some(IndexType::BTree),
			where_clause: Some("head".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "embedding_attempts".into(),
			name: "embedding_attempt_gate".into(),
			columns: vec!["tenant".into(), "build".into()],
			unique: true,
			index_type: Some(IndexType::BTree),
			where_clause: Some("state IN ('sending', 'uncertain')".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "embedding_attempts".into(),
			name: "embedding_attempt_receipt".into(),
			columns: vec!["tenant".into(), "portion".into(), "state".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "embedding_attempts".into(),
			name: "embedding_attempt_build".into(),
			columns: vec!["tenant".into(), "build".into(), "state".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// Reinhardt cannot force PostgreSQL RLS.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0075_embedding_attempts.sql").into(),
			reverse_sql: Some(
				include_str!("sql/backward/0075_embedding_attempts.sql").into(),
			),
		})
        // Reinhardt has no rollback precondition. Check the latest physical
        // attempts before removing the policy and table in the same transaction.
        .add_operation(Operation::RunSQL {
            sql: include_str!("sql/forward/0075_embedding_downgrade.sql").into(),
            reverse_sql: Some(include_str!("sql/backward/0075_embedding_downgrade.sql").into()),
        })
}
