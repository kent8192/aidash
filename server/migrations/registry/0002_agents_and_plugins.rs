// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0002_agents_and_plugins", "registry")
		.add_dependency("registry", "0001_catalog")
		.add_dependency("execution", "0002_shared_work")
		.database_only(true)
		.atomic(true)
		// One immutable version of an Agent. `task_id` keeps a definition inside the Task
		// that made it. What a Run made outlives its Task only after a person saves it.
		.add_operation(Operation::CreateTable {
			name: "workspace_agents".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("workspace_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("agent_id", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("agent_version", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("task_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("definition", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("created_by_run_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("saved_by", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("created_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
			],
			constraints: vec![
				Constraint::Unique {
					name: "workspace_agents_version_key".into(),
					columns: vec![
						"workspace_id".into(),
						"agent_id".into(),
						"agent_version".into(),
					],
				},
				Constraint::ForeignKey {
					name: "workspace_agents_workspace_fkey".into(),
					columns: vec!["workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "workspace_agents_task_fkey".into(),
					columns: vec!["workspace_id".into(), "task_id".into()],
					referenced_table: "tasks".into(),
					referenced_columns: vec!["workspace_id".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "workspace_agents_created_by_run_fkey".into(),
					columns: vec!["workspace_id".into(), "created_by_run_id".into()],
					referenced_table: "task_runs".into(),
					referenced_columns: vec!["workspace_id".into(), "id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "workspace_agents_saved_by_fkey".into(),
					columns: vec!["saved_by".into()],
					referenced_table: "identities".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "workspace_agents_definition_check".into(),
					expression: "agent_id <> '' AND agent_version <> '' \
						AND jsonb_typeof(definition) = 'object'"
						.into(),
				},
				Constraint::Check {
					name: "workspace_agents_reuse_check".into(),
					expression: "task_id IS NOT NULL OR created_by_run_id IS NULL \
						OR saved_by IS NOT NULL"
						.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "workspace_agents".into(),
			name: "workspace_agents_task".into(),
			columns: vec!["workspace_id".into(), "task_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("task_id IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "workspace_agents".into(),
			name: "workspace_agents_created_by_run".into(),
			columns: vec!["workspace_id".into(), "created_by_run_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("created_by_run_id IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// A pinned Plugin package. `source_ref` names its exact source, and `manifest` holds
		// what was accepted from it. A test records its `validation_report` and enables
		// nothing. Only a package a person saved can be enabled, and it keeps data between
		// Runs only where a person turned that on.
		.add_operation(Operation::CreateTable {
			name: "plugins".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("workspace_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("name", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("version", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("source_kind", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("source_ref", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("artifact_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("artifact_version", FieldType::Integer).with_not_null(false),
				ColumnDefinition::new("package_sha256", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("manifest", FieldType::Jsonb)
					.with_not_null(true)
					.with_default(Some("'{}'::jsonb".to_owned())),
				ColumnDefinition::new("validation_report", FieldType::Jsonb).with_not_null(false),
				ColumnDefinition::new("validated_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("enabled", FieldType::Boolean)
					.with_not_null(true)
					.with_default(Some("false".to_owned())),
				ColumnDefinition::new("keeps_data", FieldType::Boolean)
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
					name: "plugins_package_key".into(),
					columns: vec!["workspace_id".into(), "package_sha256".into()],
				},
				Constraint::Unique {
					name: "plugins_workspace_id_key".into(),
					columns: vec!["workspace_id".into(), "id".into()],
				},
				Constraint::ForeignKey {
					name: "plugins_workspace_fkey".into(),
					columns: vec!["workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "plugins_artifact_fkey".into(),
					columns: vec![
						"workspace_id".into(),
						"artifact_id".into(),
						"artifact_version".into(),
					],
					referenced_table: "artifacts".into(),
					referenced_columns: vec!["workspace_id".into(), "id".into(), "version".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "plugins_saved_by_fkey".into(),
					columns: vec!["saved_by".into()],
					referenced_table: "identities".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "plugins_source_check".into(),
					expression: "source_kind IN ('marketplace', 'github', 'artifact') \
						AND (source_kind = 'artifact') = (artifact_id IS NOT NULL) \
						AND (artifact_id IS NULL) = (artifact_version IS NULL)"
						.into(),
				},
				Constraint::Check {
					name: "plugins_package_check".into(),
					expression: "name <> '' AND version <> '' AND source_ref <> '' \
						AND package_sha256 ~ '^(sha256:)?[0-9a-f]{64}$' \
						AND jsonb_typeof(manifest) = 'object'"
						.into(),
				},
				Constraint::Check {
					name: "plugins_validation_check".into(),
					expression: "(validation_report IS NULL) = (validated_at IS NULL)".into(),
				},
				Constraint::Check {
					name: "plugins_enabled_check".into(),
					expression: "NOT enabled OR saved_by IS NOT NULL".into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "plugins".into(),
			name: "plugins_artifact".into(),
			columns: vec![
				"workspace_id".into(),
				"artifact_id".into(),
				"artifact_version".into(),
			],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("artifact_id IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// Data a Plugin chose to keep, for one Agent. A save names the `version` it started
		// from, so two Runs cannot overwrite each other unseen.
		.add_operation(Operation::CreateTable {
			name: "plugin_data".into(),
			columns: vec![
				ColumnDefinition::new("workspace_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("agent_id", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("plugin_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("version", FieldType::BigInteger)
					.with_not_null(true)
					.with_default(Some("1".to_owned())),
				ColumnDefinition::new("payload", FieldType::Bytea).with_not_null(true),
				ColumnDefinition::new("payload_sha256", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
			],
			constraints: vec![
				Constraint::PrimaryKey {
					name: "plugin_data_pkey".into(),
					columns: vec!["workspace_id".into(), "agent_id".into(), "plugin_id".into()],
				},
				Constraint::ForeignKey {
					name: "plugin_data_workspace_fkey".into(),
					columns: vec!["workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "plugin_data_plugin_fkey".into(),
					columns: vec!["workspace_id".into(), "plugin_id".into()],
					referenced_table: "plugins".into(),
					referenced_columns: vec!["workspace_id".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "plugin_data_payload_check".into(),
					expression:
						"version >= 1 AND agent_id <> '' AND octet_length(payload) <= 75497472 \
							AND payload_sha256 ~ '^(sha256:)?[0-9a-f]{64}$'"
							.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "plugin_data".into(),
			name: "plugin_data_plugin".into(),
			columns: vec!["workspace_id".into(), "plugin_id".into()],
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
			sql: include_str!("sql/forward/0002_agents_and_plugins_guards.sql").into(),
			reverse_sql: Some(
				include_str!("sql/backward/0002_agents_and_plugins_guards.sql").into(),
			),
		})
		// Reinhardt has no operation for row security. The text is `policy::enable`.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0002_agents_and_plugins_policies.sql").into(),
			reverse_sql: Some(
				include_str!("sql/backward/0002_agents_and_plugins_policies.sql").into(),
			),
		})
}
