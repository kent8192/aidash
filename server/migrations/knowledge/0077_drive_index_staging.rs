// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0077_drive_index_staging", "knowledge")
		.add_dependency("knowledge", "0076_embedding_attempts_state")
		.atomic(true)
		.database_only(true)
		.add_operation(Operation::CreateTable {
			name: "drive_index_builds".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("request_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("revision", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("target", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("owner", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("lease_until", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "drive_index_builds_tenant_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Unique {
					name: "drive_index_builds_tenant_id_key".into(),
					columns: vec!["tenant".into(), "id".into()],
				},
				Constraint::Unique {
					name: "drive_index_builds_tenant_request_id_key".into(),
					columns: vec!["tenant".into(), "request_id".into()],
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateTable {
			name: "drive_index_inputs".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("build_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("entry_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("version", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("digest", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("embedding_key", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("state", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("reason", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("passage_count", FieldType::BigInteger).with_not_null(false),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "drive_index_inputs_tenant_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "drive_index_inputs_build_id_fkey".into(),
					columns: vec!["tenant".into(), "build_id".into()],
					referenced_table: "drive_index_builds".into(),
					referenced_columns: vec!["tenant".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Unique {
					name: "drive_index_inputs_tenant_id_key".into(),
					columns: vec!["tenant".into(), "id".into()],
				},
				Constraint::Unique {
					name: "drive_index_inputs_tenant_build_id_entry_id_key".into(),
					columns: vec!["tenant".into(), "build_id".into(), "entry_id".into()],
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateTable {
			name: "drive_index_parts".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("input_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("ordinal", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("start_line", FieldType::BigInteger).with_not_null(false),
				ColumnDefinition::new("end_line", FieldType::BigInteger).with_not_null(false),
				ColumnDefinition::new("body", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("vector", FieldType::Jsonb).with_not_null(true),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "drive_index_parts_tenant_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "drive_index_parts_input_id_fkey".into(),
					columns: vec!["tenant".into(), "input_id".into()],
					referenced_table: "drive_index_inputs".into(),
					referenced_columns: vec!["tenant".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Unique {
					name: "drive_index_parts_tenant_input_id_ordinal_key".into(),
					columns: vec!["tenant".into(), "input_id".into(), "ordinal".into()],
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "drive_index_builds".into(),
			name: "drive_switch_revision".into(),
			columns: vec!["tenant".into(), "revision".into()],
			unique: true,
			index_type: Some(IndexType::BTree),
			where_clause: Some("request_id IS NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// Reinhardt cannot force PostgreSQL row-level security.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0077_drive_index_builds.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0077_drive_index_builds.sql").into()),
		})
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0077_drive_index_inputs.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0077_drive_index_inputs.sql").into()),
		})
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0077_drive_index_parts.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0077_drive_index_parts.sql").into()),
		})
}
