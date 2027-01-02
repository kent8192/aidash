// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0008_monitoring_and_activity_details", "execution")
		.add_dependency("execution", "0007_run_activities")
		.database_only(true)
		.atomic(true)
		// What a step took in and gave out (ADR 0291). The texts are long, so they are kept apart
		// from the step, without secrets, at most 64 KiB each, and until 30 days after their Task
		// has ended. There is no foreign key to `run_activities`: a row goes with its Run.
		.add_operation(Operation::CreateTable {
			name: "run_activity_contents".into(),
			columns: vec![
				ColumnDefinition::new("activity_id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("workspace_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("task_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("run_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("tool_call_id", FieldType::Text).with_not_null(false),
				// The Files and Artifact versions whose bytes can be in it, as `file:<id>` and
				// `artifact:<id>:<version>`. The row goes as soon as one of them does.
				ColumnDefinition::new("sources", FieldType::Array(Box::new(FieldType::Text)))
					.with_not_null(true)
					.with_default(Some("'{}'::text[]".to_owned())),
				ColumnDefinition::new("input_text", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("diff_text", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("output_text", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("input_truncated", FieldType::Boolean)
					.with_not_null(true)
					.with_default(Some("false".to_owned())),
				ColumnDefinition::new("diff_truncated", FieldType::Boolean)
					.with_not_null(true)
					.with_default(Some("false".to_owned())),
				ColumnDefinition::new("output_truncated", FieldType::Boolean)
					.with_not_null(true)
					.with_default(Some("false".to_owned())),
				ColumnDefinition::new("confidential", FieldType::Boolean)
					.with_not_null(true)
					.with_default(Some("false".to_owned())),
				ColumnDefinition::new("created_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "run_activity_contents_workspace_fkey".into(),
					columns: vec!["workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "run_activity_contents_run_fkey".into(),
					columns: vec!["workspace_id".into(), "task_id".into(), "run_id".into()],
					referenced_table: "task_runs".into(),
					referenced_columns: vec!["workspace_id".into(), "task_id".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "run_activity_contents_size_check".into(),
					expression: "octet_length(input_text) <= 65536 \
						AND octet_length(diff_text) <= 65536 \
						AND octet_length(output_text) <= 65536"
						.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "run_activity_contents".into(),
			name: "run_activity_contents_task".into(),
			columns: vec!["workspace_id".into(), "task_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "run_activity_contents".into(),
			name: "run_activity_contents_call".into(),
			columns: vec!["workspace_id".into(), "run_id".into(), "tool_call_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// A Run holds only its phase of now. This tells when it came into each one (ADR 0293).
		.add_operation(Operation::CreateTable {
			name: "run_phase_transitions".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("workspace_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("task_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("run_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("phase", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("wait_reason", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("stalled", FieldType::Boolean)
					.with_not_null(true)
					.with_default(Some("false".to_owned())),
				ColumnDefinition::new("recorded_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "run_phase_transitions_workspace_fkey".into(),
					columns: vec!["workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "run_phase_transitions_run_fkey".into(),
					columns: vec!["workspace_id".into(), "task_id".into(), "run_id".into()],
					referenced_table: "task_runs".into(),
					referenced_columns: vec!["workspace_id".into(), "task_id".into(), "id".into()],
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
			table: "run_phase_transitions".into(),
			name: "run_phase_transitions_recorded".into(),
			columns: vec!["workspace_id".into(), "recorded_at".into(), "id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// The past of one Run, and what goes with it when it is deleted.
		.add_operation(Operation::CreateNamedIndex {
			table: "run_phase_transitions".into(),
			name: "run_phase_transitions_run".into(),
			columns: vec!["workspace_id".into(), "run_id".into(), "recorded_at".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// What the Runs of a Workspace did lately, whatever their Tasks.
		.add_operation(Operation::CreateNamedIndex {
			table: "run_activities".into(),
			name: "run_activities_started".into(),
			columns: vec!["workspace_id".into(), "started_at".into()],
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
			sql: include_str!("sql/forward/0008_monitoring_and_activity_details_policies.sql")
				.into(),
			reverse_sql: Some(
				include_str!("sql/backward/0008_monitoring_and_activity_details_policies.sql")
					.into(),
			),
		})
}
