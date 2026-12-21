// reinhardt-migration-source: 1
// Script tool persistence (#1657): dependency lock bundles, deterministic test
// receipts, and invocation audit records with idempotency deduplication.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0133_script_tools", "registry")
		.add_dependency("registry", "0132_script_tools_descriptor")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "script_tool_dependencies".into(),
			columns: vec![
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("tool_id", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("tool_version", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("ecosystem", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("lock_digest", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("bundle_blob_ref", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("created_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![
				Constraint::PrimaryKey {
					name: "script_tool_dependencies_pkey".into(),
					columns: vec![
						"tenant".into(),
						"tool_id".into(),
						"tool_version".into(),
						"ecosystem".into(),
					],
				},
				Constraint::ForeignKey {
					name: "script_tool_dependencies_tenant_fkey".into(),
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
		.add_operation(Operation::CreateTable {
			name: "script_tool_tests".into(),
			columns: vec![
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("tool_id", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("tool_version", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("name", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("passed", FieldType::Boolean).with_not_null(true),
				ColumnDefinition::new("output_digest", FieldType::Text),
				ColumnDefinition::new("error", FieldType::Text),
				ColumnDefinition::new("ran_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![
				Constraint::PrimaryKey {
					name: "script_tool_tests_pkey".into(),
					columns: vec![
						"tenant".into(),
						"tool_id".into(),
						"tool_version".into(),
						"name".into(),
					],
				},
				Constraint::ForeignKey {
					name: "script_tool_tests_tenant_fkey".into(),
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
		.add_operation(Operation::CreateTable {
			name: "script_tool_invocations".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("node", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("tool_id", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("tool_version", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("run_id", FieldType::Uuid),
				ColumnDefinition::new("task_id", FieldType::Uuid),
				ColumnDefinition::new("duty_id", FieldType::Uuid),
				ColumnDefinition::new("caller_kind", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("image_digest", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("idempotency_key", FieldType::Text),
				ColumnDefinition::new("replay", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("status", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("error", FieldType::Text),
				ColumnDefinition::new("logs", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("started_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("ended_at", FieldType::TimestampTz),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "script_tool_invocations_tenant_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "script_tool_invocations_replay_check".into(),
					expression: "replay IN ('read_only', 'idempotent', 'unsafe')".into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "script_tool_invocations".into(),
			name: "script_tool_invocations_idempotency_uniq".into(),
			columns: vec![
				"tenant".into(),
				"idempotency_key".into(),
				"tool_id".into(),
				"tool_version".into(),
			],
			unique: true,
			index_type: Some(IndexType::BTree),
			where_clause: Some("idempotency_key IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
}
