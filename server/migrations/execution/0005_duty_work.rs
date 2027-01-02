// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0005_duty_work", "execution")
		.add_dependency("execution", "0004_effects_and_spending")
		.add_dependency("workspaces", "0005_duties")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::AddConstraintDefinition {
			table: "tasks".into(),
			constraint: Constraint::ForeignKey {
				name: "tasks_duty_event_fkey".into(),
				columns: vec!["workspace_id".into(), "duty_event_id".into()],
				referenced_table: "duty_events".into(),
				referenced_columns: vec!["workspace_id".into(), "id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "external_operations".into(),
			constraint: Constraint::ForeignKey {
				name: "external_operations_advance_consent_fkey".into(),
				columns: vec!["workspace_id".into(), "advance_consent_id".into()],
				referenced_table: "duty_advance_consents".into(),
				referenced_columns: vec!["workspace_id".into(), "id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		// One call of a script by exactly one caller. A repeat under the same
		// `idempotency_key` finds the first call, and `request_sha256` refuses a different
		// request under that key.
		.add_operation(Operation::CreateTable {
			name: "script_calls".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("workspace_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("tenant_id", FieldType::Uuid)
					.with_not_null(true)
					.with_default(Some("public.aidash_scope_tenant()".to_owned())),
				ColumnDefinition::new("script_tool_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("run_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("duty_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("caller_identity_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("idempotency_key", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("request_sha256", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("input", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("output", FieldType::Jsonb).with_not_null(false),
				ColumnDefinition::new("error", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("logs", FieldType::Jsonb)
					.with_not_null(true)
					.with_default(Some("'[]'::jsonb".to_owned())),
				ColumnDefinition::new("image_digest", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("status", FieldType::Text)
					.with_not_null(true)
					.with_default(Some("'running'::text".to_owned())),
				ColumnDefinition::new("started_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
				ColumnDefinition::new("ended_at", FieldType::TimestampTz).with_not_null(false),
			],
			constraints: vec![
				Constraint::Unique {
					name: "script_calls_workspace_id_key".into(),
					columns: vec!["workspace_id".into(), "id".into()],
				},
				Constraint::ForeignKey {
					name: "script_calls_workspace_fkey".into(),
					columns: vec!["workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "script_calls_workspace_tenant_fkey".into(),
					columns: vec!["tenant_id".into(), "workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["tenant_id".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "script_calls_script_tool_fkey".into(),
					columns: vec!["tenant_id".into(), "script_tool_id".into()],
					referenced_table: "tenant_script_tools".into(),
					referenced_columns: vec!["tenant_id".into(), "id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: Some(DeferrableOption::Deferred),
				},
				Constraint::ForeignKey {
					name: "script_calls_run_fkey".into(),
					columns: vec!["workspace_id".into(), "run_id".into()],
					referenced_table: "task_runs".into(),
					referenced_columns: vec!["workspace_id".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "script_calls_duty_fkey".into(),
					columns: vec!["workspace_id".into(), "duty_id".into()],
					referenced_table: "duties".into(),
					referenced_columns: vec!["workspace_id".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "script_calls_caller_fkey".into(),
					columns: vec!["caller_identity_id".into()],
					referenced_table: "identities".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "script_calls_caller_check".into(),
					expression: "num_nonnulls(run_id, duty_id, caller_identity_id) = 1".into(),
				},
				Constraint::Check {
					name: "script_calls_status_check".into(),
					expression:
						"status IN ('running', 'succeeded', 'refused', 'failed', 'cancelled', \
							'uncertain') AND (status = 'running') = (ended_at IS NULL) \
							AND (output IS NULL OR status = 'succeeded')"
							.into(),
				},
				Constraint::Check {
					name: "script_calls_request_check".into(),
					expression:
						"request_sha256 ~ '^(sha256:)?[0-9a-f]{64}$' AND idempotency_key <> '' \
							AND jsonb_typeof(logs) = 'array'"
							.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "script_calls".into(),
			name: "script_calls_idempotency_key".into(),
			columns: vec![
				"workspace_id".into(),
				"script_tool_id".into(),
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
			table: "script_calls".into(),
			name: "script_calls_script_tool".into(),
			columns: vec![
				"tenant_id".into(),
				"script_tool_id".into(),
				"started_at".into(),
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
			table: "script_calls".into(),
			name: "script_calls_run".into(),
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
			table: "script_calls".into(),
			name: "script_calls_duty".into(),
			columns: vec!["workspace_id".into(), "duty_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("duty_id IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "script_calls".into(),
			name: "script_calls_running".into(),
			columns: vec!["started_at".into(), "workspace_id".into(), "id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("status = 'running'".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// Reinhardt has no operation for row security. The text is `policy::enable`.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0005_duty_work_policies.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0005_duty_work_policies.sql").into()),
		})
}
