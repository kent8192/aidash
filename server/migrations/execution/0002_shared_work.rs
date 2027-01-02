// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0002_shared_work", "execution")
		.add_dependency("execution", "0001_tasks")
		.database_only(true)
		.atomic(true)
		// Exclusive work on one resource of one input version. A grant ends 30 minutes
		// after it began whatever happens. An ended grant is free at once, without a cleanup
		// job: the next one raises `claim_generation` in the same row.
		.add_operation(Operation::CreateTable {
			name: "work_claims".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("workspace_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("task_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("resource_kind", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("resource_key", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("input_version", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("holder_run_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("claim_generation", FieldType::BigInteger)
					.with_not_null(true),
				ColumnDefinition::new("initial_granted_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
				ColumnDefinition::new("hard_cap_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("expires_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("released_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new(
					"waiting_run_ids",
					FieldType::Array(Box::new(FieldType::Uuid)),
				)
				.with_not_null(true)
				.with_default(Some("'{}'::uuid[]".to_owned())),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
			],
			constraints: vec![
				Constraint::Unique {
					name: "work_claims_workspace_id_key".into(),
					columns: vec!["workspace_id".into(), "id".into()],
				},
				Constraint::Unique {
					name: "work_claims_generation_key".into(),
					columns: vec![
						"task_id".into(),
						"resource_kind".into(),
						"resource_key".into(),
						"input_version".into(),
						"claim_generation".into(),
					],
				},
				Constraint::ForeignKey {
					name: "work_claims_workspace_fkey".into(),
					columns: vec!["workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "work_claims_task_fkey".into(),
					columns: vec!["workspace_id".into(), "task_id".into()],
					referenced_table: "tasks".into(),
					referenced_columns: vec!["workspace_id".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "work_claims_holder_fkey".into(),
					columns: vec![
						"workspace_id".into(),
						"task_id".into(),
						"holder_run_id".into(),
					],
					referenced_table: "task_runs".into(),
					referenced_columns: vec!["workspace_id".into(), "task_id".into(), "id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "work_claims_resource_check".into(),
					expression:
						"resource_kind <> '' AND resource_key <> '' AND input_version <> ''".into(),
				},
				Constraint::Check {
					name: "work_claims_clock_check".into(),
					expression: "hard_cap_at <= initial_granted_at + interval '30 minutes' \
						AND expires_at > initial_granted_at AND expires_at <= hard_cap_at \
						AND (released_at IS NULL OR released_at >= initial_granted_at)"
						.into(),
				},
				Constraint::Check {
					name: "work_claims_waiters_check".into(),
					expression: "claim_generation >= 1 \
						AND array_position(waiting_run_ids, NULL) IS NULL"
						.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "work_claims".into(),
			name: "work_claims_active_key".into(),
			columns: vec![
				"task_id".into(),
				"resource_kind".into(),
				"resource_key".into(),
				"input_version".into(),
			],
			unique: true,
			index_type: Some(IndexType::BTree),
			where_clause: Some("released_at IS NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "work_claims".into(),
			name: "work_claims_holder".into(),
			columns: vec![
				"workspace_id".into(),
				"task_id".into(),
				"holder_run_id".into(),
			],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// The progress that already earned a renewal. The same progress cannot earn another,
		// and a count of processed units earns one only by passing every earlier count.
		.add_operation(Operation::CreateTable {
			name: "work_claim_renewals".into(),
			columns: vec![
				ColumnDefinition::new("claim_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("progress_fingerprint", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("workspace_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("claim_generation", FieldType::BigInteger)
					.with_not_null(true),
				ColumnDefinition::new("counted_unit", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("counted_through", FieldType::BigInteger)
					.with_not_null(false),
				ColumnDefinition::new("renewed_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
				ColumnDefinition::new("expires_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![
				Constraint::PrimaryKey {
					name: "work_claim_renewals_pkey".into(),
					columns: vec!["claim_id".into(), "progress_fingerprint".into()],
				},
				Constraint::ForeignKey {
					name: "work_claim_renewals_workspace_fkey".into(),
					columns: vec!["workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "work_claim_renewals_claim_fkey".into(),
					columns: vec!["workspace_id".into(), "claim_id".into()],
					referenced_table: "work_claims".into(),
					referenced_columns: vec!["workspace_id".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "work_claim_renewals_progress_check".into(),
					expression: "progress_fingerprint <> '' AND claim_generation >= 1 \
						AND num_nonnulls(counted_unit, counted_through) IN (0, 2) \
						AND expires_at > renewed_at"
						.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "work_claim_renewals".into(),
			name: "work_claim_renewals_claim".into(),
			columns: vec!["workspace_id".into(), "claim_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// The one history of a Task. The Board is the rows with a `board_kind`.
		.add_operation(Operation::CreateTable {
			name: "messages".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("workspace_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("task_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("author_kind", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("author_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("reply_to_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("board_kind", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("body", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("artifact_refs", FieldType::Jsonb)
					.with_not_null(true)
					.with_default(Some("'[]'::jsonb".to_owned())),
				ColumnDefinition::new("claim_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("mcp_client_id", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("mcp_client_name", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("mcp_answer_source", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("created_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
			],
			constraints: vec![
				Constraint::Unique {
					name: "messages_workspace_task_id_key".into(),
					columns: vec!["workspace_id".into(), "task_id".into(), "id".into()],
				},
				Constraint::Check {
					name: "messages_mcp_client_check".into(),
					expression: "(mcp_client_id IS NULL) = (mcp_client_name IS NULL) \
						AND (mcp_client_id IS NULL OR (mcp_client_id <> '' AND mcp_client_name <> '')) \
						AND (mcp_answer_source IS NULL OR (mcp_client_id IS NOT NULL AND mcp_answer_source IN ('human_dialog', 'model_tool')))"
						.into(),
				},
				Constraint::ForeignKey {
					name: "messages_workspace_fkey".into(),
					columns: vec!["workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "messages_task_fkey".into(),
					columns: vec!["workspace_id".into(), "task_id".into()],
					referenced_table: "tasks".into(),
					referenced_columns: vec!["workspace_id".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "messages_reply_to_fkey".into(),
					columns: vec![
						"workspace_id".into(),
						"task_id".into(),
						"reply_to_id".into(),
					],
					referenced_table: "messages".into(),
					referenced_columns: vec!["workspace_id".into(), "task_id".into(), "id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "messages_claim_fkey".into(),
					columns: vec!["workspace_id".into(), "claim_id".into()],
					referenced_table: "work_claims".into(),
					referenced_columns: vec!["workspace_id".into(), "id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "messages_board_kind_check".into(),
					expression: "board_kind IN ('announcement', 'claim', 'finding', 'progress', \
						'handover', 'candidate_submitted', 'judge_defect', 'goal_revised', \
						'question')"
						.into(),
				},
				Constraint::Check {
					name: "messages_content_check".into(),
					expression: "author_kind <> '' AND jsonb_typeof(artifact_refs) = 'array'"
						.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "messages".into(),
			name: "messages_history".into(),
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
		.add_operation(Operation::CreateNamedIndex {
			table: "messages".into(),
			name: "messages_board".into(),
			columns: vec![
				"workspace_id".into(),
				"task_id".into(),
				"created_at".into(),
				"id".into(),
			],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("board_kind IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "messages".into(),
			name: "messages_replies".into(),
			columns: vec![
				"workspace_id".into(),
				"task_id".into(),
				"reply_to_id".into(),
			],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("reply_to_id IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "messages".into(),
			name: "messages_claims".into(),
			columns: vec!["workspace_id".into(), "claim_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("claim_id IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// What a Run is shown at its next turn. `presented_at` says it was shown, never
		// that the Agent acted on it.
		.add_operation(Operation::CreateTable {
			name: "run_notices".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("workspace_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("task_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("run_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("kind", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("message_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("payload", FieldType::Jsonb)
					.with_not_null(true)
					.with_default(Some("'{}'::jsonb".to_owned())),
				ColumnDefinition::new("created_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
				ColumnDefinition::new("presented_at", FieldType::TimestampTz).with_not_null(false),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "run_notices_workspace_fkey".into(),
					columns: vec!["workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "run_notices_run_fkey".into(),
					columns: vec!["workspace_id".into(), "task_id".into(), "run_id".into()],
					referenced_table: "task_runs".into(),
					referenced_columns: vec!["workspace_id".into(), "task_id".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "run_notices_message_fkey".into(),
					columns: vec!["workspace_id".into(), "task_id".into(), "message_id".into()],
					referenced_table: "messages".into(),
					referenced_columns: vec!["workspace_id".into(), "task_id".into(), "id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "run_notices_content_check".into(),
					expression: "kind <> '' AND jsonb_typeof(payload) = 'object'".into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "run_notices".into(),
			name: "run_notices_run".into(),
			columns: vec![
				"workspace_id".into(),
				"task_id".into(),
				"run_id".into(),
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
		.add_operation(Operation::CreateNamedIndex {
			table: "run_notices".into(),
			name: "run_notices_message".into(),
			columns: vec!["workspace_id".into(), "task_id".into(), "message_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("message_id IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// A published result. `id` names the Artifact and `version` its content. Nothing
		// but `withdrawn_at` can change after publication.
		.add_operation(Operation::CreateTable {
			name: "artifacts".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("version", FieldType::Integer).with_not_null(true),
				ColumnDefinition::new("workspace_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("task_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("name", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("sha256", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("size_bytes", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("storage_key", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("media_type", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("author_run_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("author_generation", FieldType::BigInteger)
					.with_not_null(true),
				ColumnDefinition::new("input_version", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("completed_range", FieldType::Jsonb).with_not_null(false),
				ColumnDefinition::new("files_manifest", FieldType::Jsonb).with_not_null(false),
				ColumnDefinition::new("created_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
				ColumnDefinition::new("withdrawn_at", FieldType::TimestampTz).with_not_null(false),
			],
			constraints: vec![
				Constraint::PrimaryKey {
					name: "artifacts_pkey".into(),
					columns: vec!["id".into(), "version".into()],
				},
				Constraint::Unique {
					name: "artifacts_name_version_key".into(),
					columns: vec![
						"workspace_id".into(),
						"task_id".into(),
						"name".into(),
						"version".into(),
					],
				},
				Constraint::Unique {
					name: "artifacts_workspace_id_version_key".into(),
					columns: vec!["workspace_id".into(), "id".into(), "version".into()],
				},
				Constraint::ForeignKey {
					name: "artifacts_workspace_fkey".into(),
					columns: vec!["workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "artifacts_task_fkey".into(),
					columns: vec!["workspace_id".into(), "task_id".into()],
					referenced_table: "tasks".into(),
					referenced_columns: vec!["workspace_id".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "artifacts_author_fkey".into(),
					columns: vec![
						"workspace_id".into(),
						"task_id".into(),
						"author_run_id".into(),
					],
					referenced_table: "task_runs".into(),
					referenced_columns: vec!["workspace_id".into(), "task_id".into(), "id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "artifacts_content_check".into(),
					expression: "version >= 1 AND size_bytes >= 0 AND author_generation >= 1 \
						AND name <> '' AND sha256 ~ '^(sha256:)?[0-9a-f]{64}$'"
						.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "artifacts".into(),
			name: "artifacts_author".into(),
			columns: vec![
				"workspace_id".into(),
				"task_id".into(),
				"author_run_id".into(),
			],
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
			sql: include_str!("sql/forward/0002_shared_work_guards.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0002_shared_work_guards.sql").into()),
		})
		// Reinhardt has no operation for row security. The text is `policy::enable`.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0002_shared_work_policies.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0002_shared_work_policies.sql").into()),
		})
}
