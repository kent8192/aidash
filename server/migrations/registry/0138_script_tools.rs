// reinhardt-migration-source: 1
// Script tool persistence (#1657): stored dependency bundles, example test
// receipts, invocations with their server-owned links, and the child Agent
// Tasks Script tools start.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0138_script_tools", "registry")
		.add_dependency("registry", "0137_script_tools_descriptor")
		// `core_blobs` keeps the dependency bundles.
		.add_dependency("execution", "0112_content_blobs")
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
				ColumnDefinition::new("digest", FieldType::Text).with_not_null(true),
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
					name: "script_tool_dependencies_core_blobs_fkey".into(),
					columns: vec!["tenant".into(), "digest".into()],
					referenced_table: "core_blobs".into(),
					referenced_columns: vec!["tenant".into(), "digest".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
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
				ColumnDefinition::new("image_digest", FieldType::Text).with_not_null(true),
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
				Constraint::Check {
					name: "script_tool_tests_image_check".into(),
					expression: "image_digest ~ '^sha256:[0-9a-f]{64}$'".into(),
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
				ColumnDefinition::new("caller_subject", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("caller_scope", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("parent_invocation_id", FieldType::Uuid),
				ColumnDefinition::new("input", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("request_digest", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("output", FieldType::Jsonb),
				ColumnDefinition::new("dispatched_at", FieldType::TimestampTz),
				ColumnDefinition::new("image_digest", FieldType::Text),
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
				Constraint::Check {
					name: "script_tool_invocations_status_check".into(),
					expression: "status IN ('running', 'succeeded', 'refused', 'failed', 'cancelled', 'uncertain') AND (status = 'running') = (ended_at IS NULL) AND (output IS NULL OR status = 'succeeded')".into(),
				},
				Constraint::Check {
					name: "script_tool_invocations_image_check".into(),
					expression: "image_digest IS NULL OR image_digest ~ '^sha256:[0-9a-f]{64}$'".into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateTable {
			name: "script_tool_agent_calls".into(),
			columns: vec![
				ColumnDefinition::new("task_id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("node", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("run_id", FieldType::Uuid),
				ColumnDefinition::new("parent_invocation_id", FieldType::Uuid),
				ColumnDefinition::new("caller_task_id", FieldType::Uuid),
				ColumnDefinition::new("caller_subject", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("draft_digest", FieldType::Text),
				ColumnDefinition::new("request_digest", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("output_schema", FieldType::Jsonb),
				ColumnDefinition::new("event_key", FieldType::Text),
				ColumnDefinition::new("detached", FieldType::Boolean).with_not_null(true),
				ColumnDefinition::new("stopped_at", FieldType::TimestampTz),
				ColumnDefinition::new("created_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "script_tool_agent_calls_tenant_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "script_tool_agent_calls_event_check".into(),
					expression: "detached = (event_key IS NOT NULL)".into(),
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
				"node".into(),
				"caller_scope".into(),
				"tool_id".into(),
				"tool_version".into(),
				"idempotency_key".into(),
			],
			unique: true,
			index_type: Some(IndexType::BTree),
			where_clause: Some("idempotency_key IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "script_tool_invocations".into(),
			name: "script_tool_invocations_run_idx".into(),
			columns: vec!["tenant".into(), "run_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "script_tool_invocations".into(),
			name: "script_tool_invocations_task_idx".into(),
			columns: vec!["task_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "script_tool_invocations".into(),
			name: "script_tool_invocations_parent_idx".into(),
			columns: vec!["tenant".into(), "parent_invocation_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "script_tool_invocations".into(),
			name: "script_tool_invocations_history_idx".into(),
			columns: vec!["tenant".into(), "tool_id".into(), "tool_version".into(), "started_at".into(), "id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "script_tool_agent_calls".into(),
			name: "script_tool_agent_calls_caller_idx".into(),
			columns: vec!["tenant".into(), "caller_task_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "script_tool_agent_calls".into(),
			name: "script_tool_agent_calls_parent_idx".into(),
			columns: vec!["tenant".into(), "parent_invocation_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
}
