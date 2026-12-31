// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0001_catalog", "registry")
		.add_dependency("identity", "0002_connections")
		.database_only(true)
		.atomic(true)
		// A model a Run may name. It names exactly which account pays: one Tenant Connection, or
		// without one the Owner's plan in a Personal Tenant.
		.add_operation(Operation::CreateTable {
			name: "tenant_models".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("name", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("connection_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("definition", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("enabled", FieldType::Boolean)
					.with_not_null(true)
					.with_default(Some("true".to_owned())),
				ColumnDefinition::new("created_by", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("created_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
			],
			constraints: vec![
				Constraint::Unique {
					name: "tenant_models_name_key".into(),
					columns: vec!["tenant_id".into(), "name".into()],
				},
				Constraint::Unique {
					name: "tenant_models_tenant_id_key".into(),
					columns: vec!["tenant_id".into(), "id".into()],
				},
				Constraint::ForeignKey {
					name: "tenant_models_tenant_fkey".into(),
					columns: vec!["tenant_id".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "tenant_models_connection_fkey".into(),
					columns: vec!["tenant_id".into(), "connection_id".into()],
					referenced_table: "tenant_connections".into(),
					referenced_columns: vec!["tenant_id".into(), "id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "tenant_models_created_by_fkey".into(),
					columns: vec!["created_by".into()],
					referenced_table: "identities".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "tenant_models_definition_check".into(),
					expression: "name <> '' AND jsonb_typeof(definition) = 'object'".into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "tenant_models".into(),
			name: "tenant_models_connection".into(),
			columns: vec!["tenant_id".into(), "connection_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("connection_id IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateTable {
			name: "tenant_skills".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("skill_id", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("version", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("definition", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("sha256", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("enabled", FieldType::Boolean)
					.with_not_null(true)
					.with_default(Some("true".to_owned())),
				ColumnDefinition::new("saved_by", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("created_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
			],
			constraints: vec![
				Constraint::Unique {
					name: "tenant_skills_version_key".into(),
					columns: vec!["tenant_id".into(), "skill_id".into(), "version".into()],
				},
				Constraint::ForeignKey {
					name: "tenant_skills_tenant_fkey".into(),
					columns: vec!["tenant_id".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "tenant_skills_saved_by_fkey".into(),
					columns: vec!["saved_by".into()],
					referenced_table: "identities".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "tenant_skills_content_check".into(),
					expression: "skill_id <> '' AND version <> '' AND sha256 ~ \
						'^(sha256:)?[0-9a-f]{64}$' AND jsonb_typeof(definition) = 'object'"
						.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		// A standalone script. Callers pin an exact version. `definition` names its language,
		// its schemas, what it may do through the Script SDK and whether a lost call may run
		// again.
		.add_operation(Operation::CreateTable {
			name: "tenant_script_tools".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("name", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("version", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("description", FieldType::Text)
					.with_not_null(true)
					.with_default(Some("''::text".to_owned())),
				ColumnDefinition::new("definition", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("source_code", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("sha256", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("enabled", FieldType::Boolean)
					.with_not_null(true)
					.with_default(Some("true".to_owned())),
				ColumnDefinition::new("created_by", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("created_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
			],
			constraints: vec![
				Constraint::Unique {
					name: "tenant_script_tools_version_key".into(),
					columns: vec!["tenant_id".into(), "name".into(), "version".into()],
				},
				Constraint::Unique {
					name: "tenant_script_tools_tenant_id_key".into(),
					columns: vec!["tenant_id".into(), "id".into()],
				},
				Constraint::ForeignKey {
					name: "tenant_script_tools_tenant_fkey".into(),
					columns: vec!["tenant_id".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "tenant_script_tools_created_by_fkey".into(),
					columns: vec!["created_by".into()],
					referenced_table: "identities".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "tenant_script_tools_content_check".into(),
					expression: "name <> '' AND version <> '' AND sha256 ~ \
						'^(sha256:)?[0-9a-f]{64}$' AND jsonb_typeof(definition) = 'object'"
						.into(),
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
