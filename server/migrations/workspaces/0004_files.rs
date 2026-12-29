// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0004_files", "workspaces")
		.add_dependency("workspaces", "0003_workspace_lookups")
		.database_only(true)
		.atomic(true)
		// A resumable upload (Tus). `writer` lets one request append at a time without a
		// database lock across the transfer.
		.add_operation(Operation::CreateTable {
			name: "uploads".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("workspace_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("created_by", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("file_name", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("media_type", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("total_bytes", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("received_bytes", FieldType::BigInteger)
					.with_not_null(true)
					.with_default(Some("0".to_owned())),
				ColumnDefinition::new("storage_key", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("parts", FieldType::Jsonb)
					.with_not_null(true)
					.with_default(Some("'[]'::jsonb".to_owned())),
				ColumnDefinition::new("sha256", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("writer", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("writer_expires_at", FieldType::TimestampTz)
					.with_not_null(false),
				ColumnDefinition::new("expires_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("completed_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("created_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
			],
			constraints: vec![
				Constraint::Unique {
					name: "uploads_workspace_id_key".into(),
					columns: vec!["workspace_id".into(), "id".into()],
				},
				Constraint::ForeignKey {
					name: "uploads_workspace_fkey".into(),
					columns: vec!["workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "uploads_created_by_fkey".into(),
					columns: vec!["created_by".into()],
					referenced_table: "identities".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "uploads_progress_check".into(),
					expression: "received_bytes >= 0 AND received_bytes <= total_bytes".into(),
				},
				Constraint::Check {
					name: "uploads_parts_check".into(),
					expression: "jsonb_typeof(parts) = 'array'".into(),
				},
				Constraint::Check {
					name: "uploads_writer_check".into(),
					expression: "(writer IS NULL) = (writer_expires_at IS NULL)".into(),
				},
				Constraint::Check {
					name: "uploads_completion_check".into(),
					expression: "(completed_at IS NULL OR (received_bytes = total_bytes \
						AND sha256 IS NOT NULL)) AND (sha256 IS NULL \
						OR sha256 ~ '^(sha256:)?[0-9a-f]{64}$')"
						.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "uploads".into(),
			name: "uploads_abandoned".into(),
			columns: vec!["expires_at".into(), "workspace_id".into(), "id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("completed_at IS NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// An input or reference file. `id` names the file and `version` its content, so a
		// Work Claim or a Memory note can name the exact input. Deletion keeps the row.
		.add_operation(Operation::CreateTable {
			name: "workspace_files".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("version", FieldType::Integer).with_not_null(true),
				ColumnDefinition::new("workspace_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("path", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("sha256", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("size_bytes", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("media_type", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("storage_key", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("created_by", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("created_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
				ColumnDefinition::new("deleted_at", FieldType::TimestampTz).with_not_null(false),
			],
			constraints: vec![
				Constraint::PrimaryKey {
					name: "workspace_files_pkey".into(),
					columns: vec!["id".into(), "version".into()],
				},
				Constraint::Unique {
					name: "workspace_files_workspace_id_version_key".into(),
					columns: vec!["workspace_id".into(), "id".into(), "version".into()],
				},
				Constraint::ForeignKey {
					name: "workspace_files_workspace_fkey".into(),
					columns: vec!["workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "workspace_files_created_by_fkey".into(),
					columns: vec!["created_by".into()],
					referenced_table: "identities".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "workspace_files_content_check".into(),
					expression: "version >= 1 AND size_bytes >= 0 AND path <> '' \
						AND sha256 ~ '^(sha256:)?[0-9a-f]{64}$'"
						.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "workspace_files".into(),
			name: "workspace_files_live_path_version_key".into(),
			columns: vec!["workspace_id".into(), "path".into(), "version".into()],
			unique: true,
			index_type: Some(IndexType::BTree),
			where_clause: Some("deleted_at IS NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// Reinhardt has no operation for triggers.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0004_files_guards.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0004_files_guards.sql").into()),
		})
		// Reinhardt has no operation for row security. The text is `policy::enable`.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0004_files_policies.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0004_files_policies.sql").into()),
		})
}
