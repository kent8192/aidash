// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0009_core_nats_notices_and_peer_wait", "execution")
		.add_dependency("execution", "0008_monitoring_and_activity_details")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "messages".into(),
			column: ColumnDefinition::new(
				"recipient_run_ids",
				FieldType::Array(Box::new(FieldType::Uuid)),
			)
				.with_not_null(true)
				.with_default(Some("'{}'::uuid[]".to_owned())),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "messages".into(),
			column: ColumnDefinition::new("priority", FieldType::Text)
				.with_not_null(true)
				.with_default(Some("'normal'".to_owned())),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "messages".into(),
			column: ColumnDefinition::new("reason", FieldType::Text).with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "messages".into(),
			column: ColumnDefinition::new("task_seq", FieldType::BigInteger)
				.with_not_null(true)
				.with_default(Some("0".to_owned())),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "messages".into(),
			column: ColumnDefinition::new("goal_revision", FieldType::Integer).with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "messages".into(),
			column: ColumnDefinition::new("stream_seq", FieldType::BigInteger)
				.with_not_null(true)
				.with_default(Some("0".to_owned())),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "run_notices".into(),
			column: ColumnDefinition::new("task_seq", FieldType::BigInteger)
				.with_not_null(true)
				.with_default(Some("0".to_owned())),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "run_notices".into(),
			column: ColumnDefinition::new("priority", FieldType::Text)
				.with_not_null(true)
				.with_default(Some("'normal'".to_owned())),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "run_notices".into(),
			column: ColumnDefinition::new("reason", FieldType::Text).with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "run_notices".into(),
			column: ColumnDefinition::new("delivery_state", FieldType::Text)
				.with_not_null(true)
				.with_default(Some("'pending'".to_owned())),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "run_notices".into(),
			column: ColumnDefinition::new("interrupted_at", FieldType::TimestampTz).with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "run_notices".into(),
			column: ColumnDefinition::new("grouped_with", FieldType::Uuid).with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "task_runs".into(),
			column: ColumnDefinition::new("peer_wait_deadline_at", FieldType::TimestampTz).with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "task_runs".into(),
			column: ColumnDefinition::new("retry_wait_at", FieldType::TimestampTz).with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "task_runs".into(),
			column: ColumnDefinition::new("stall_paused_at", FieldType::TimestampTz).with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "run_activities".into(),
			column: ColumnDefinition::new("stream_seq", FieldType::BigInteger)
				.with_not_null(true)
				.with_default(Some("0".to_owned())),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "tasks".into(),
			column: ColumnDefinition::new("stream_seq", FieldType::BigInteger)
				.with_not_null(true)
				.with_default(Some("0".to_owned())),
			mysql_options: None,
		})

		.add_operation(Operation::CreateTable {
			name: "task_state_events".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid).with_not_null(true).with_primary_key(true),
				ColumnDefinition::new("workspace_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("task_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("status", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("current_goal_revision", FieldType::Integer).with_not_null(true),
				ColumnDefinition::new("stream_seq", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("recorded_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "task_state_events_workspace_fkey".into(),
					columns: vec!["workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "task_state_events_task_fkey".into(),
					columns: vec!["workspace_id".into(), "task_id".into()],
					referenced_table: "tasks".into(),
					referenced_columns: vec!["workspace_id".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		// Reinhardt has no operation for forced row security (policy::enable).
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0009_policies.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0009_policies.sql").into()),
		})
		// Reinhardt has no operation for a shared counter and a scoped, ordered backfill.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0009_core_nats_notices_and_peer_wait.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0009_core_nats_notices_and_peer_wait.sql").into()),
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "messages".into(),
			name: "messages_workspace_stream".into(),
			columns: vec!["workspace_id".into(), "stream_seq".into()],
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
			name: "messages_task_stream".into(),
			columns: vec!["workspace_id".into(), "task_id".into(), "stream_seq".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "run_activities".into(),
			name: "run_activities_workspace_stream".into(),
			columns: vec!["workspace_id".into(), "stream_seq".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "run_activities".into(),
			name: "run_activities_task_stream".into(),
			columns: vec!["workspace_id".into(), "task_id".into(), "stream_seq".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "task_state_events".into(),
			name: "task_state_events_workspace_stream".into(),
			columns: vec!["workspace_id".into(), "stream_seq".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "task_state_events".into(),
			name: "task_state_events_task_stream".into(),
			columns: vec!["workspace_id".into(), "task_id".into(), "stream_seq".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "tasks".into(),
			name: "tasks_workspace_stream".into(),
			columns: vec!["workspace_id".into(), "stream_seq".into()],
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
			name: "messages_task_sequence".into(),
			columns: vec!["workspace_id".into(), "task_id".into(), "task_seq".into()],
			unique: true,
			index_type: Some(IndexType::BTree),
			where_clause: Some("task_seq > 0".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "task_runs".into(),
			name: "task_runs_ready_by_age".into(),
			columns: vec!["last_progress_at".into(), "workspace_id".into(), "task_id".into(), "id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("phase = 'ready'".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "task_runs".into(),
			name: "task_runs_lease_due".into(),
			columns: vec!["lease_expires_at".into(), "workspace_id".into(), "task_id".into(), "id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("lease_expires_at IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "task_runs".into(),
			name: "task_runs_peer_due".into(),
			columns: vec!["peer_wait_deadline_at".into(), "workspace_id".into(), "task_id".into(), "id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("peer_wait_deadline_at IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "task_runs".into(),
			name: "task_runs_retry_due".into(),
			columns: vec!["retry_wait_at".into(), "workspace_id".into(), "task_id".into(), "id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("retry_wait_at IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "work_claims".into(),
			name: "work_claims_expiry".into(),
			columns: vec!["expires_at".into(), "workspace_id".into(), "task_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("released_at IS NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "task_help_requests".into(),
			name: "task_help_requests_waiting".into(),
			columns: vec!["created_at".into(), "workspace_id".into(), "task_id".into(), "id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("status = 'waiting'".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "run_notices".into(),
			name: "run_notices_diagnostics".into(),
			columns: vec!["workspace_id".into(), "task_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("payload <> '{}'::jsonb OR reason IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "tasks".into(),
			name: "tasks_ended".into(),
			columns: vec!["ended_at".into(), "workspace_id".into(), "id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("ended_at IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
}
