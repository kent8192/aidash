// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0002_collections", "knowledge")
		.add_dependency("knowledge", "0001_memory")
		.add_dependency("execution", "0005_duty_work")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "collections".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("workspace_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("slug", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("label", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("retention_days", FieldType::Integer).with_not_null(false),
				ColumnDefinition::new("created_by", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("created_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
				ColumnDefinition::new("deleted_by", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("deleted_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("purge_after", FieldType::TimestampTz).with_not_null(false),
			],
			constraints: vec![
				Constraint::Unique {
					name: "collections_workspace_id_key".into(),
					columns: vec!["workspace_id".into(), "id".into()],
				},
				Constraint::ForeignKey {
					name: "collections_workspace_fkey".into(),
					columns: vec!["workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "collections_name_check".into(),
					expression: "slug ~ '^[a-z][a-z0-9_-]{0,127}$' AND label <> ''".into(),
				},
				Constraint::Check {
					name: "collections_retention_check".into(),
					expression: "retention_days >= 1".into(),
				},
				Constraint::Check {
					name: "collections_deletion_check".into(),
					expression: "num_nonnulls(deleted_by, deleted_at, purge_after) IN (0, 3)"
						.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "collections".into(),
			name: "collections_live_slug_key".into(),
			columns: vec!["workspace_id".into(), "slug".into()],
			unique: true,
			index_type: Some(IndexType::BTree),
			where_clause: Some("deleted_at IS NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "collections".into(),
			name: "collections_purge_due".into(),
			columns: vec!["purge_after".into(), "workspace_id".into(), "id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("purge_after IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateTable {
			name: "collection_rules".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("workspace_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("collection_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("field_path", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("kind", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("value_type", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("target_collection_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("created_by", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("created_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
			],
			constraints: vec![
				Constraint::Unique {
					name: "collection_rules_definition_key".into(),
					columns: vec![
						"workspace_id".into(),
						"collection_id".into(),
						"field_path".into(),
						"kind".into(),
					],
				},
				Constraint::Unique {
					name: "collection_rules_workspace_collection_id_key".into(),
					columns: vec!["workspace_id".into(), "collection_id".into(), "id".into()],
				},
				Constraint::ForeignKey {
					name: "collection_rules_workspace_fkey".into(),
					columns: vec!["workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "collection_rules_collection_fkey".into(),
					columns: vec!["workspace_id".into(), "collection_id".into()],
					referenced_table: "collections".into(),
					referenced_columns: vec!["workspace_id".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "collection_rules_target_fkey".into(),
					columns: vec!["workspace_id".into(), "target_collection_id".into()],
					referenced_table: "collections".into(),
					referenced_columns: vec!["workspace_id".into(), "id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "collection_rules_kind_check".into(),
					expression: "kind IN ('unique', 'required', 'type', 'reference') \
						AND (kind = 'type') = (value_type IS NOT NULL) AND (value_type IS NULL \
						OR value_type IN ('text', 'number', 'integer', 'boolean', 'datetime')) \
						AND (kind = 'reference') = (target_collection_id IS NOT NULL) \
						AND field_path <> ''"
						.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "collection_rules".into(),
			name: "collection_rules_target".into(),
			columns: vec!["workspace_id".into(), "target_collection_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("target_collection_id IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// The current state of a Record. A write names the `version` it read.
		.add_operation(Operation::CreateTable {
			name: "collection_records".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("workspace_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("collection_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("version", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("data", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("created_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
				ColumnDefinition::new("deleted_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("purge_after", FieldType::TimestampTz).with_not_null(false),
			],
			constraints: vec![
				Constraint::Unique {
					name: "collection_records_workspace_collection_id_key".into(),
					columns: vec!["workspace_id".into(), "collection_id".into(), "id".into()],
				},
				Constraint::ForeignKey {
					name: "collection_records_workspace_fkey".into(),
					columns: vec!["workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "collection_records_collection_fkey".into(),
					columns: vec!["workspace_id".into(), "collection_id".into()],
					referenced_table: "collections".into(),
					referenced_columns: vec!["workspace_id".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "collection_records_data_check".into(),
					expression: "version >= 1 AND jsonb_typeof(data) = 'object'".into(),
				},
				Constraint::Check {
					name: "collection_records_deletion_check".into(),
					expression: "(deleted_at IS NULL) = (purge_after IS NULL)".into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "collection_records".into(),
			name: "collection_records_live".into(),
			columns: vec![
				"workspace_id".into(),
				"collection_id".into(),
				"created_at".into(),
				"id".into(),
			],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("deleted_at IS NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "collection_records".into(),
			name: "collection_records_purge_due".into(),
			columns: vec!["purge_after".into(), "workspace_id".into(), "id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("purge_after IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// Every version of a Record and who wrote it. A repeated request finds its first
		// version by `request_key`, and `request_sha256` refuses another request under it.
		.add_operation(Operation::CreateTable {
			name: "collection_record_versions".into(),
			columns: vec![
				ColumnDefinition::new("record_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("version", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("workspace_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("collection_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("change_kind", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("data", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("changed_fields", FieldType::Jsonb)
					.with_not_null(true)
					.with_default(Some("'[]'::jsonb".to_owned())),
				ColumnDefinition::new("evidence", FieldType::Jsonb)
					.with_not_null(true)
					.with_default(Some("'[]'::jsonb".to_owned())),
				ColumnDefinition::new("changed_by", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("run_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("script_call_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("request_key", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("request_sha256", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("changed_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
			],
			constraints: vec![
				Constraint::PrimaryKey {
					name: "collection_record_versions_pkey".into(),
					columns: vec!["record_id".into(), "version".into()],
				},
				Constraint::ForeignKey {
					name: "collection_record_versions_workspace_fkey".into(),
					columns: vec!["workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "collection_record_versions_record_fkey".into(),
					columns: vec![
						"workspace_id".into(),
						"collection_id".into(),
						"record_id".into(),
					],
					referenced_table: "collection_records".into(),
					referenced_columns: vec![
						"workspace_id".into(),
						"collection_id".into(),
						"id".into(),
					],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "collection_record_versions_run_fkey".into(),
					columns: vec!["workspace_id".into(), "run_id".into()],
					referenced_table: "task_runs".into(),
					referenced_columns: vec!["workspace_id".into(), "id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "collection_record_versions_script_call_fkey".into(),
					columns: vec!["workspace_id".into(), "script_call_id".into()],
					referenced_table: "script_calls".into(),
					referenced_columns: vec!["workspace_id".into(), "id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "collection_record_versions_change_check".into(),
					expression: "change_kind IN ('inserted', 'updated', 'deleted', 'restored') \
						AND version >= 1 AND jsonb_typeof(data) = 'object' \
						AND jsonb_typeof(changed_fields) = 'array' \
						AND jsonb_typeof(evidence) = 'array' AND changed_by <> ''"
						.into(),
				},
				Constraint::Check {
					name: "collection_record_versions_request_check".into(),
					expression: "(request_key IS NULL) = (request_sha256 IS NULL) \
						AND (request_sha256 IS NULL \
						OR request_sha256 ~ '^(sha256:)?[0-9a-f]{64}$')"
						.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "collection_record_versions".into(),
			name: "collection_record_versions_request_key".into(),
			columns: vec![
				"workspace_id".into(),
				"collection_id".into(),
				"request_key".into(),
			],
			unique: true,
			index_type: Some(IndexType::BTree),
			where_clause: Some("request_key IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "collection_record_versions".into(),
			name: "collection_record_versions_record".into(),
			columns: vec![
				"workspace_id".into(),
				"collection_id".into(),
				"record_id".into(),
			],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "collection_record_versions".into(),
			name: "collection_record_versions_age".into(),
			columns: vec![
				"workspace_id".into(),
				"collection_id".into(),
				"changed_at".into(),
			],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "collection_record_versions".into(),
			name: "collection_record_versions_run".into(),
			columns: vec!["workspace_id".into(), "run_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("run_id IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "collection_record_versions".into(),
			name: "collection_record_versions_script_call".into(),
			columns: vec!["workspace_id".into(), "script_call_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("script_call_id IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// What a `unique` rule has already seen (ADR 0247). Two writes of the same value
		// meet on this key even when they arrive together.
		.add_operation(Operation::CreateTable {
			name: "collection_unique_values".into(),
			columns: vec![
				ColumnDefinition::new("rule_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("record_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("workspace_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("collection_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("normalized_value", FieldType::Text).with_not_null(true),
			],
			constraints: vec![
				Constraint::PrimaryKey {
					name: "collection_unique_values_pkey".into(),
					columns: vec!["rule_id".into(), "record_id".into()],
				},
				Constraint::Unique {
					name: "collection_unique_values_value_key".into(),
					columns: vec!["rule_id".into(), "normalized_value".into()],
				},
				Constraint::ForeignKey {
					name: "collection_unique_values_workspace_fkey".into(),
					columns: vec!["workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "collection_unique_values_rule_fkey".into(),
					columns: vec![
						"workspace_id".into(),
						"collection_id".into(),
						"rule_id".into(),
					],
					referenced_table: "collection_rules".into(),
					referenced_columns: vec![
						"workspace_id".into(),
						"collection_id".into(),
						"id".into(),
					],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "collection_unique_values_record_fkey".into(),
					columns: vec![
						"workspace_id".into(),
						"collection_id".into(),
						"record_id".into(),
					],
					referenced_table: "collection_records".into(),
					referenced_columns: vec![
						"workspace_id".into(),
						"collection_id".into(),
						"id".into(),
					],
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
			table: "collection_unique_values".into(),
			name: "collection_unique_values_record".into(),
			columns: vec![
				"workspace_id".into(),
				"collection_id".into(),
				"record_id".into(),
			],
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
			sql: include_str!("sql/forward/0002_collections_guards.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0002_collections_guards.sql").into()),
		})
		// Reinhardt has no operation for row security. The text is `policy::enable`.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0002_collections_policies.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0002_collections_policies.sql").into()),
		})
}
