// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0001_memory", "knowledge")
		.add_dependency("workspaces", "0002_workspaces")
		.database_only(true)
		.atomic(true)
		// The Workspace's Memory. Every note is only a suggestion, whoever wrote it. A note
		// derived from an item names that item and version, and is hidden once the item is
		// gone. `revision` refuses a late background write over a person's edit.
		.add_operation(Operation::CreateTable {
			name: "memory_notes".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("workspace_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("title", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("body", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("tags", FieldType::Array(Box::new(FieldType::Text)))
					.with_not_null(true)
					.with_default(Some("'{}'::text[]".to_owned())),
				ColumnDefinition::new("revision", FieldType::BigInteger)
					.with_not_null(true)
					.with_default(Some("1".to_owned())),
				ColumnDefinition::new("deleted_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("source_item_kind", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("source_item_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("source_item_version", FieldType::Integer)
					.with_not_null(false),
				ColumnDefinition::new("updated_by_kind", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("created_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "memory_notes_workspace_fkey".into(),
					columns: vec!["workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "memory_notes_source_check".into(),
					expression: "(source_item_kind IS NULL) = (source_item_id IS NULL) \
						AND (source_item_version IS NULL OR source_item_id IS NOT NULL)"
						.into(),
				},
				Constraint::Check {
					name: "memory_notes_content_check".into(),
					expression: "revision >= 1 AND title <> '' AND updated_by_kind <> '' \
						AND array_position(tags, NULL) IS NULL"
						.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "memory_notes".into(),
			name: "memory_notes_live".into(),
			columns: vec!["workspace_id".into(), "updated_at".into(), "id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("deleted_at IS NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "memory_notes".into(),
			name: "memory_notes_source".into(),
			columns: vec![
				"workspace_id".into(),
				"source_item_kind".into(),
				"source_item_id".into(),
			],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("source_item_id IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "memory_notes".into(),
			name: "memory_notes_workspace".into(),
			columns: vec!["workspace_id".into(), "id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// Reinhardt has no operation for triggers.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0001_memory_guards.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0001_memory_guards.sql").into()),
		})
		// Reinhardt has no operation for row security. The text is `policy::enable`.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0001_memory_policies.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0001_memory_policies.sql").into()),
		})
}
