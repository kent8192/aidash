// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0007_run_activities", "execution")
		.add_dependency("execution", "0006_runner_journal")
		.database_only(true)
		.atomic(true)
		// What a Run did, in one ledger for the built-in model loop and every external
		// harness (ADR 0291). `source_bytes_read` counts the source material that reached the
		// model. `payload` never holds a secret value or a credential profile.
		.add_operation(Operation::CreateTable {
			name: "run_activities".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("workspace_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("task_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("run_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("sequence", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("harness_kind", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("activity_kind", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("label", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("status", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("started_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
				ColumnDefinition::new("finished_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("input_tokens", FieldType::BigInteger).with_not_null(false),
				ColumnDefinition::new("output_tokens", FieldType::BigInteger).with_not_null(false),
				ColumnDefinition::new("cost_nanocredits", FieldType::BigInteger)
					.with_not_null(false),
				ColumnDefinition::new("source_bytes_read", FieldType::BigInteger)
					.with_not_null(true)
					.with_default(Some("0".to_owned())),
				ColumnDefinition::new("payload", FieldType::Jsonb)
					.with_not_null(true)
					.with_default(Some("'{}'::jsonb".to_owned())),
			],
			constraints: vec![
				Constraint::Unique {
					name: "run_activities_sequence_key".into(),
					columns: vec!["run_id".into(), "sequence".into()],
				},
				Constraint::ForeignKey {
					name: "run_activities_workspace_fkey".into(),
					columns: vec!["workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "run_activities_run_fkey".into(),
					columns: vec!["workspace_id".into(), "task_id".into(), "run_id".into()],
					referenced_table: "task_runs".into(),
					referenced_columns: vec!["workspace_id".into(), "task_id".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "run_activities_harness_kind_check".into(),
					expression: "harness_kind IN ('internal_model', 'claude_code', 'codex', \
						'antigravity')"
						.into(),
				},
				Constraint::Check {
					name: "run_activities_activity_kind_check".into(),
					expression: "activity_kind IN ('dispatch_started', 'dispatch_finished', \
						'acp_turn_started', 'acp_turn_finished', 'tool_call', 'tool_update', \
						'plan_update', 'coordination_call', 'notice_delivered', 'source_read', \
						'execution_pod', 'environment')"
						.into(),
				},
				Constraint::Check {
					name: "run_activities_amounts_check".into(),
					expression: "sequence >= 0 AND input_tokens >= 0 AND output_tokens >= 0 \
						AND cost_nanocredits >= 0 AND source_bytes_read >= 0 \
						AND jsonb_typeof(payload) = 'object'"
						.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "run_activities".into(),
			name: "run_activities_task".into(),
			columns: vec![
				"workspace_id".into(),
				"task_id".into(),
				"started_at".into(),
				"id".into(),
			],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// Reinhardt has no operation for row security. The text is `policy::enable`.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0007_run_activities_policies.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0007_run_activities_policies.sql").into()),
		})
}
