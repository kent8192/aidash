// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0001_catalog", "registry")
		.add_dependency("identity", "0002_connections")
		.database_only(true)
		.atomic(true)
		// A model a Run may name. It names exactly which account pays: one Workspace
		// Connection, or the Owner's plan in a Personal Workspace.
		.add_operation(Operation::CreateTable {
			name: "workspace_models".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("workspace_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("name", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("provider", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("model", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("connection_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("uses_plan_connection", FieldType::Boolean)
					.with_not_null(true)
					.with_default(Some("false".to_owned())),
				ColumnDefinition::new("definition", FieldType::Jsonb)
					.with_not_null(true)
					.with_default(Some("'{}'::jsonb".to_owned())),
				ColumnDefinition::new("enabled", FieldType::Boolean)
					.with_not_null(true)
					.with_default(Some("true".to_owned())),
				ColumnDefinition::new("created_by", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("created_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
			],
			constraints: vec![
				Constraint::Unique {
					name: "workspace_models_name_key".into(),
					columns: vec!["workspace_id".into(), "name".into()],
				},
				Constraint::ForeignKey {
					name: "workspace_models_workspace_fkey".into(),
					columns: vec!["workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "workspace_models_connection_fkey".into(),
					columns: vec!["workspace_id".into(), "connection_id".into()],
					referenced_table: "workspace_connections".into(),
					referenced_columns: vec!["workspace_id".into(), "id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "workspace_models_created_by_fkey".into(),
					columns: vec!["created_by".into()],
					referenced_table: "identities".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "workspace_models_payer_check".into(),
					expression: "NOT (uses_plan_connection AND connection_id IS NOT NULL)".into(),
				},
				Constraint::Check {
					name: "workspace_models_definition_check".into(),
					expression: "name <> '' AND provider <> '' AND model <> '' \
						AND jsonb_typeof(definition) = 'object'"
						.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "workspace_models".into(),
			name: "workspace_models_connection".into(),
			columns: vec!["workspace_id".into(), "connection_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("connection_id IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateTable {
			name: "workspace_skills".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("workspace_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("name", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("version", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("description", FieldType::Text)
					.with_not_null(true)
					.with_default(Some("''::text".to_owned())),
				ColumnDefinition::new("instructions", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("files_manifest", FieldType::Jsonb)
					.with_not_null(true)
					.with_default(Some("'[]'::jsonb".to_owned())),
				ColumnDefinition::new("sha256", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("enabled", FieldType::Boolean)
					.with_not_null(true)
					.with_default(Some("true".to_owned())),
				ColumnDefinition::new("saved_by", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("created_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
			],
			constraints: vec![
				Constraint::Unique {
					name: "workspace_skills_version_key".into(),
					columns: vec!["workspace_id".into(), "name".into(), "version".into()],
				},
				Constraint::ForeignKey {
					name: "workspace_skills_workspace_fkey".into(),
					columns: vec!["workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "workspace_skills_saved_by_fkey".into(),
					columns: vec!["saved_by".into()],
					referenced_table: "identities".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "workspace_skills_content_check".into(),
					expression:
						"name <> '' AND version <> '' AND sha256 ~ '^(sha256:)?[0-9a-f]{64}$' \
							AND jsonb_typeof(files_manifest) = 'array'"
							.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		// A standalone script. Callers pin an exact version. `effects` lists what it may
		// do through the Script SDK, and `replay` whether a lost call may run again.
		.add_operation(Operation::CreateTable {
			name: "script_tools".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("workspace_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("name", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("version", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("language", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("source", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("sha256", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("input_schema", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("output_schema", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("effects", FieldType::Array(Box::new(FieldType::Text)))
					.with_not_null(true),
				ColumnDefinition::new("replay", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("dependencies", FieldType::Jsonb)
					.with_not_null(true)
					.with_default(Some("'[]'::jsonb".to_owned())),
				ColumnDefinition::new("tests", FieldType::Jsonb)
					.with_not_null(true)
					.with_default(Some("'[]'::jsonb".to_owned())),
				ColumnDefinition::new("enabled", FieldType::Boolean)
					.with_not_null(true)
					.with_default(Some("false".to_owned())),
				ColumnDefinition::new("saved_by", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("created_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
			],
			constraints: vec![
				Constraint::Unique {
					name: "script_tools_version_key".into(),
					columns: vec!["workspace_id".into(), "name".into(), "version".into()],
				},
				Constraint::Unique {
					name: "script_tools_workspace_id_key".into(),
					columns: vec!["workspace_id".into(), "id".into()],
				},
				Constraint::ForeignKey {
					name: "script_tools_workspace_fkey".into(),
					columns: vec!["workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "script_tools_saved_by_fkey".into(),
					columns: vec!["saved_by".into()],
					referenced_table: "identities".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "script_tools_language_check".into(),
					expression: "language IN ('python', 'typescript', 'shell')".into(),
				},
				Constraint::Check {
					name: "script_tools_replay_check".into(),
					expression: "replay IN ('read_only', 'idempotent', 'unsafe')".into(),
				},
				Constraint::Check {
					name: "script_tools_content_check".into(),
					expression:
						"name <> '' AND version <> '' AND sha256 ~ '^(sha256:)?[0-9a-f]{64}$' \
							AND jsonb_typeof(input_schema) = 'object' \
							AND jsonb_typeof(output_schema) = 'object' \
							AND jsonb_typeof(dependencies) = 'array' \
							AND jsonb_typeof(tests) = 'array' \
							AND array_position(effects, NULL) IS NULL"
							.into(),
				},
				Constraint::Check {
					name: "script_tools_enabled_check".into(),
					expression: "NOT enabled OR saved_by IS NOT NULL".into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		// Reinhardt has no operation for triggers.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0001_catalog_guards.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0001_catalog_guards.sql").into()),
		})
		// Reinhardt has no operation for row security. The text is `policy::enable`.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0001_catalog_policies.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0001_catalog_policies.sql").into()),
		})
}
