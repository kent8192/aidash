// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0002_agents_and_plugins", "registry")
		.add_dependency("registry", "0001_catalog")
		.database_only(true)
		.atomic(true)
		// One immutable version of an Agent that a person saved. What a Run made lives in
		// `task_specialists` until then. `created_by_run_id` only tells where it came from: that
		// Run belongs to a Workspace, which can be purged without it.
		.add_operation(Operation::CreateTable {
			name: "tenant_agents".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("agent_id", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("agent_version", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("name", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("description", FieldType::Text)
					.with_not_null(true)
					.with_default(Some("''::text".to_owned())),
				ColumnDefinition::new("engine", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("definition", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("saved_by", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("created_by_run_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("created_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
			],
			constraints: vec![
				Constraint::Unique {
					name: "tenant_agents_version_key".into(),
					columns: vec![
						"tenant_id".into(),
						"agent_id".into(),
						"agent_version".into(),
					],
				},
				Constraint::ForeignKey {
					name: "tenant_agents_tenant_fkey".into(),
					columns: vec!["tenant_id".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "tenant_agents_saved_by_fkey".into(),
					columns: vec!["saved_by".into()],
					referenced_table: "identities".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "tenant_agents_definition_check".into(),
					expression: "agent_id <> '' AND agent_version <> '' AND name <> '' AND \
						jsonb_typeof(engine) = 'object' AND jsonb_typeof(definition) = 'object'"
						.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		// A pinned Plugin package. `source` names its exact source, and `manifest` holds what
		// was accepted from it. A test records its `check_report` and enables nothing. Only a
		// package a person saved can be enabled. One that came from an Artifact also needs its
		// own copy in `package_blob_key`, so no other Workspace has to read the Artifact. A
		// package keeps data between Runs only where a person turned that on.
		.add_operation(Operation::CreateTable {
			name: "tenant_plugins".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("name", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("version", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("source", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("digest", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("package_blob_key", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("manifest", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("check_report", FieldType::Jsonb).with_not_null(false),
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
					name: "tenant_plugins_package_key".into(),
					columns: vec!["tenant_id".into(), "digest".into()],
				},
				Constraint::Unique {
					name: "tenant_plugins_tenant_id_key".into(),
					columns: vec!["tenant_id".into(), "id".into()],
				},
				Constraint::ForeignKey {
					name: "tenant_plugins_tenant_fkey".into(),
					columns: vec!["tenant_id".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "tenant_plugins_saved_by_fkey".into(),
					columns: vec!["saved_by".into()],
					referenced_table: "identities".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "tenant_plugins_package_check".into(),
					expression: "name <> '' AND version <> '' AND digest ~ \
						'^(sha256:)?[0-9a-f]{64}$' AND jsonb_typeof(source) = 'object' AND \
						jsonb_typeof(manifest) = 'object'"
						.into(),
				},
				Constraint::Check {
					name: "tenant_plugins_enabled_check".into(),
					expression: "NOT enabled OR (saved_by IS NOT NULL AND (source ->> 'kind' IS \
						DISTINCT FROM 'artifact' OR package_blob_key IS NOT NULL))"
						.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		// Data a Plugin chose to keep, for one Agent in one Workspace. A save names the
		// `version` it started from, so two Runs cannot overwrite each other unseen.
		.add_operation(Operation::CreateTable {
			name: "plugin_data".into(),
			columns: vec![
				ColumnDefinition::new("workspace_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("tenant_id", FieldType::Uuid)
					.with_not_null(true)
					.with_default(Some("public.aidash_scope_tenant()".to_owned())),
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
					name: "plugin_data_workspace_tenant_fkey".into(),
					columns: vec!["tenant_id".into(), "workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["tenant_id".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "plugin_data_plugin_fkey".into(),
					columns: vec!["tenant_id".into(), "plugin_id".into()],
					referenced_table: "tenant_plugins".into(),
					referenced_columns: vec!["tenant_id".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "plugin_data_payload_check".into(),
					expression: "version >= 1 AND agent_id <> '' AND octet_length(payload) <= \
						75497472 AND payload_sha256 ~ '^(sha256:)?[0-9a-f]{64}$'"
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
			columns: vec!["tenant_id".into(), "plugin_id".into()],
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
