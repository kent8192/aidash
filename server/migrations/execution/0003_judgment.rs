// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0003_judgment", "execution")
		.add_dependency("execution", "0002_shared_work")
		.database_only(true)
		.atomic(true)
		// A submitted answer with its exact Artifact versions. One candidate per Task is
		// judged at a time, and identical open submissions are the same row.
		.add_operation(Operation::CreateTable {
			name: "completion_candidates".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("workspace_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("task_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("goal_revision", FieldType::Integer).with_not_null(true),
				ColumnDefinition::new("submitter_run_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("content_fingerprint", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("answer_text", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("artifact_versions", FieldType::Jsonb)
					.with_not_null(true)
					.with_default(Some("'[]'::jsonb".to_owned())),
				ColumnDefinition::new("status", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("superseded_by_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("created_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
			],
			constraints: vec![
				Constraint::Unique {
					name: "completion_candidates_workspace_task_id_key".into(),
					columns: vec!["workspace_id".into(), "task_id".into(), "id".into()],
				},
				Constraint::ForeignKey {
					name: "completion_candidates_workspace_fkey".into(),
					columns: vec!["workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "completion_candidates_goal_fkey".into(),
					columns: vec![
						"workspace_id".into(),
						"task_id".into(),
						"goal_revision".into(),
					],
					referenced_table: "task_goal_revisions".into(),
					referenced_columns: vec![
						"workspace_id".into(),
						"task_id".into(),
						"goal_revision".into(),
					],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "completion_candidates_submitter_fkey".into(),
					columns: vec![
						"workspace_id".into(),
						"task_id".into(),
						"submitter_run_id".into(),
					],
					referenced_table: "task_runs".into(),
					referenced_columns: vec!["workspace_id".into(), "task_id".into(), "id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "completion_candidates_superseded_by_fkey".into(),
					columns: vec![
						"workspace_id".into(),
						"task_id".into(),
						"superseded_by_id".into(),
					],
					referenced_table: "completion_candidates".into(),
					referenced_columns: vec!["workspace_id".into(), "task_id".into(), "id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "completion_candidates_status_check".into(),
					expression:
						"status IN ('pending_judgment', 'queued', 'superseded', 'accepted', \
							'defect_reported', 'needs_human_decision') \
							AND (superseded_by_id IS NULL OR status = 'superseded')"
							.into(),
				},
				Constraint::Check {
					name: "completion_candidates_content_check".into(),
					expression: "content_fingerprint <> '' \
						AND jsonb_typeof(artifact_versions) = 'array' \
						AND superseded_by_id IS DISTINCT FROM id"
						.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "completion_candidates".into(),
			name: "completion_candidates_one_pending".into(),
			columns: vec!["task_id".into()],
			unique: true,
			index_type: Some(IndexType::BTree),
			where_clause: Some("status = 'pending_judgment'".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "completion_candidates".into(),
			name: "completion_candidates_open_content_key".into(),
			columns: vec![
				"task_id".into(),
				"goal_revision".into(),
				"content_fingerprint".into(),
			],
			unique: true,
			index_type: Some(IndexType::BTree),
			where_clause: Some("status IN ('pending_judgment', 'queued')".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "completion_candidates".into(),
			name: "completion_candidates_queue".into(),
			columns: vec![
				"workspace_id".into(),
				"task_id".into(),
				"created_at".into(),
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
		// One started judgment. A discarded attempt keeps its number, so it still counts
		// toward the Task's limit. A verdict is stored before `finished_at`, which is set when
		// it is applied or discarded, so recovery applies it without paying for another.
		// `defect_report` holds what the judge wrote with its verdict.
		.add_operation(Operation::CreateTable {
			name: "judgment_attempts".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("workspace_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("task_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("candidate_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("goal_revision", FieldType::Integer).with_not_null(true),
				ColumnDefinition::new("judge_run_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("attempt_number", FieldType::Integer).with_not_null(true),
				ColumnDefinition::new("dispatches", FieldType::Integer)
					.with_not_null(true)
					.with_default(Some("0".to_owned())),
				ColumnDefinition::new("verdict", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("defect_report", FieldType::Jsonb).with_not_null(false),
				ColumnDefinition::new("discarded", FieldType::Boolean)
					.with_not_null(true)
					.with_default(Some("false".to_owned())),
				ColumnDefinition::new("created_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
				ColumnDefinition::new("finished_at", FieldType::TimestampTz).with_not_null(false),
			],
			constraints: vec![
				Constraint::Unique {
					name: "judgment_attempts_number_key".into(),
					columns: vec!["task_id".into(), "attempt_number".into()],
				},
				Constraint::ForeignKey {
					name: "judgment_attempts_workspace_fkey".into(),
					columns: vec!["workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "judgment_attempts_candidate_fkey".into(),
					columns: vec![
						"workspace_id".into(),
						"task_id".into(),
						"candidate_id".into(),
					],
					referenced_table: "completion_candidates".into(),
					referenced_columns: vec!["workspace_id".into(), "task_id".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "judgment_attempts_judge_fkey".into(),
					columns: vec![
						"workspace_id".into(),
						"task_id".into(),
						"judge_run_id".into(),
					],
					referenced_table: "task_runs".into(),
					referenced_columns: vec!["workspace_id".into(), "task_id".into(), "id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "judgment_attempts_verdict_check".into(),
					expression:
						"verdict IN ('accepted', 'defect_reported', 'needs_human_decision') \
							AND (NOT discarded OR finished_at IS NOT NULL)"
							.into(),
				},
				Constraint::Check {
					name: "judgment_attempts_defect_check".into(),
					expression: "CASE WHEN verdict IS NULL THEN defect_report IS NULL \
						ELSE verdict <> 'defect_reported' OR defect_report IS NOT NULL END"
						.into(),
				},
				Constraint::Check {
					name: "judgment_attempts_number_check".into(),
					expression: "attempt_number >= 1 AND goal_revision >= 1 AND dispatches >= 0"
						.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "judgment_attempts".into(),
			name: "judgment_attempts_one_open".into(),
			columns: vec!["candidate_id".into()],
			unique: true,
			index_type: Some(IndexType::BTree),
			where_clause: Some("finished_at IS NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "judgment_attempts".into(),
			name: "judgment_attempts_task".into(),
			columns: vec![
				"workspace_id".into(),
				"task_id".into(),
				"candidate_id".into(),
			],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "tasks".into(),
			constraint: Constraint::ForeignKey {
				name: "tasks_deliverable_fkey".into(),
				columns: vec![
					"workspace_id".into(),
					"id".into(),
					"deliverable_candidate_id".into(),
				],
				referenced_table: "completion_candidates".into(),
				referenced_columns: vec!["workspace_id".into(), "task_id".into(), "id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		// Reinhardt has no operation for triggers.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0003_judgment_guards.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0003_judgment_guards.sql").into()),
		})
		// Reinhardt has no operation for row security. The text is `policy::enable`.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0003_judgment_policies.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0003_judgment_policies.sql").into()),
		})
}
