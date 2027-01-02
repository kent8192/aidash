// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0001_tasks", "execution")
		.add_dependency("workspaces", "0002_workspaces")
		.database_only(true)
		.atomic(true)
		// One Goal, one outcome. Only an accepted candidate completes a Task. The two
		// counters keep their value across restarts and never pass their limit.
		.add_operation(Operation::CreateTable {
			name: "tasks".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("workspace_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("requester_identity_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("title", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("status", FieldType::Text)
					.with_not_null(true)
					.with_default(Some("'active'::text".to_owned())),
				ColumnDefinition::new("current_goal_revision", FieldType::Integer)
					.with_not_null(true)
					.with_default(Some("1".to_owned())),
				ColumnDefinition::new("initial_participants", FieldType::Integer)
					.with_not_null(true)
					.with_default(Some("3".to_owned())),
				ColumnDefinition::new("max_concurrency", FieldType::Integer).with_not_null(true),
				ColumnDefinition::new("max_judgment_attempts", FieldType::Integer)
					.with_not_null(true),
				ColumnDefinition::new("started_judgment_attempts", FieldType::Integer)
					.with_not_null(true)
					.with_default(Some("0".to_owned())),
				ColumnDefinition::new("max_all_retired_review_rounds", FieldType::Integer)
					.with_not_null(true),
				ColumnDefinition::new("all_retired_review_rounds", FieldType::Integer)
					.with_not_null(true)
					.with_default(Some("0".to_owned())),
				ColumnDefinition::new("deliverable_candidate_id", FieldType::Uuid)
					.with_not_null(false),
				ColumnDefinition::new("duty_event_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("mcp_client_id", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("mcp_client_name", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("ended_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("outcome_delivered_at", FieldType::TimestampTz)
					.with_not_null(false),
				ColumnDefinition::new("created_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
			],
			constraints: vec![
				Constraint::Unique {
					name: "tasks_workspace_id_key".into(),
					columns: vec!["workspace_id".into(), "id".into()],
				},
				Constraint::ForeignKey {
					name: "tasks_workspace_fkey".into(),
					columns: vec!["workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "tasks_requester_fkey".into(),
					columns: vec!["requester_identity_id".into()],
					referenced_table: "identities".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "tasks_mcp_client_check".into(),
					expression: "(mcp_client_id IS NULL) = (mcp_client_name IS NULL) \
						AND (mcp_client_id IS NULL OR (mcp_client_id <> '' AND mcp_client_name <> ''))"
						.into(),
				},
				Constraint::Check {
					name: "tasks_status_check".into(),
					expression:
						"status IN ('active', 'waiting_for_human', 'completed', 'stopped', \
							'failed')"
							.into(),
				},
				Constraint::Check {
					name: "tasks_goal_revision_check".into(),
					expression: "current_goal_revision >= 1".into(),
				},
				Constraint::Check {
					name: "tasks_participation_check".into(),
					expression: "initial_participants BETWEEN 1 AND 1024 \
						AND max_concurrency BETWEEN initial_participants AND 1024"
						.into(),
				},
				Constraint::Check {
					name: "tasks_judgment_attempts_check".into(),
					expression:
						"max_judgment_attempts >= 1 AND started_judgment_attempts BETWEEN 0 \
							AND max_judgment_attempts"
							.into(),
				},
				Constraint::Check {
					name: "tasks_review_rounds_check".into(),
					expression:
						"all_retired_review_rounds BETWEEN 0 AND max_all_retired_review_rounds"
							.into(),
				},
				Constraint::Check {
					name: "tasks_deliverable_check".into(),
					expression: "(status = 'completed') = (deliverable_candidate_id IS NOT NULL)"
						.into(),
				},
				Constraint::Check {
					name: "tasks_outcome_check".into(),
					expression:
						"(status IN ('completed', 'stopped', 'failed')) = (ended_at IS NOT \
							NULL) AND (outcome_delivered_at IS NULL OR ended_at IS NOT NULL)"
							.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "tasks".into(),
			name: "tasks_recent".into(),
			columns: vec!["workspace_id".into(), "created_at".into(), "id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// The open Tasks of a Workspace. Every paid call adds up what they keep for their Goal
		// judges, for all Workspaces of the Tenant and while it holds the Tenant's row.
		.add_operation(Operation::CreateNamedIndex {
			table: "tasks".into(),
			name: "tasks_open".into(),
			columns: vec!["workspace_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("status IN ('active', 'waiting_for_human')".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "tasks".into(),
			name: "tasks_duty_event_key".into(),
			columns: vec!["workspace_id".into(), "duty_event_id".into()],
			unique: true,
			index_type: Some(IndexType::BTree),
			where_clause: Some("duty_event_id IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "tasks".into(),
			name: "tasks_undelivered_outcomes".into(),
			columns: vec!["ended_at".into(), "workspace_id".into(), "id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("ended_at IS NOT NULL AND outcome_delivered_at IS NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// Every Goal the Requester agreed to. A revision never changes once written.
		.add_operation(Operation::CreateTable {
			name: "task_goal_revisions".into(),
			columns: vec![
				ColumnDefinition::new("task_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("goal_revision", FieldType::Integer).with_not_null(true),
				ColumnDefinition::new("workspace_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("goal", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("approved_by", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("created_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
			],
			constraints: vec![
				Constraint::PrimaryKey {
					name: "task_goal_revisions_pkey".into(),
					columns: vec!["task_id".into(), "goal_revision".into()],
				},
				Constraint::Unique {
					name: "task_goal_revisions_workspace_task_revision_key".into(),
					columns: vec![
						"workspace_id".into(),
						"task_id".into(),
						"goal_revision".into(),
					],
				},
				Constraint::ForeignKey {
					name: "task_goal_revisions_workspace_fkey".into(),
					columns: vec!["workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "task_goal_revisions_task_fkey".into(),
					columns: vec!["workspace_id".into(), "task_id".into()],
					referenced_table: "tasks".into(),
					referenced_columns: vec!["workspace_id".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "task_goal_revisions_approved_by_fkey".into(),
					columns: vec!["approved_by".into()],
					referenced_table: "identities".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "task_goal_revisions_goal_check".into(),
					expression: "goal_revision >= 1 AND goal <> ''".into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		// A Task always has the text of its current Goal. Checked at commit, because
		// the two rows are written together.
		.add_operation(Operation::AddConstraintDefinition {
			table: "tasks".into(),
			constraint: Constraint::ForeignKey {
				name: "tasks_current_goal_fkey".into(),
				columns: vec![
					"workspace_id".into(),
					"id".into(),
					"current_goal_revision".into(),
				],
				referenced_table: "task_goal_revisions".into(),
				referenced_columns: vec![
					"workspace_id".into(),
					"task_id".into(),
					"goal_revision".into(),
				],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: Some(DeferrableOption::Deferred),
			},
		})
		// One participant's Run. A Run holds a lease exactly while it is running, and each
		// acquisition advances `execution_generation`, which fences late writes and Egress.
		// `wait_key` names what releases a wait. A released wait is `ready` with its
		// `wait_reason` still set, so demand can tell it from a new Run.
		.add_operation(Operation::CreateTable {
			name: "task_runs".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("workspace_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("task_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("role_kind", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("agent_id", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("agent_version", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("is_task_local_specialist", FieldType::Boolean)
					.with_not_null(true)
					.with_default(Some("false".to_owned())),
				ColumnDefinition::new("phase", FieldType::Text)
					.with_not_null(true)
					.with_default(Some("'ready'::text".to_owned())),
				ColumnDefinition::new("phase_changed_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
				ColumnDefinition::new("wait_reason", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("wait_key", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("execution_generation", FieldType::BigInteger)
					.with_not_null(true)
					.with_default(Some("0".to_owned())),
				ColumnDefinition::new("lease_holder_worker_id", FieldType::Text)
					.with_not_null(false),
				ColumnDefinition::new("lease_expires_at", FieldType::TimestampTz)
					.with_not_null(false),
				ColumnDefinition::new("last_progress_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
				ColumnDefinition::new("stall_warned_at", FieldType::TimestampTz)
					.with_not_null(false),
				ColumnDefinition::new("scratch_checkpoint_id", FieldType::Uuid)
					.with_not_null(false),
				ColumnDefinition::new("scratch_gap_detected", FieldType::Boolean)
					.with_not_null(true)
					.with_default(Some("false".to_owned())),
				ColumnDefinition::new("image_digest", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("context_state", FieldType::Jsonb)
					.with_not_null(true)
					.with_default(Some("'{}'::jsonb".to_owned())),
				ColumnDefinition::new("created_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
			],
			constraints: vec![
				Constraint::Unique {
					name: "task_runs_workspace_id_key".into(),
					columns: vec!["workspace_id".into(), "id".into()],
				},
				Constraint::Unique {
					name: "task_runs_workspace_task_id_key".into(),
					columns: vec!["workspace_id".into(), "task_id".into(), "id".into()],
				},
				Constraint::ForeignKey {
					name: "task_runs_workspace_fkey".into(),
					columns: vec!["workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "task_runs_task_fkey".into(),
					columns: vec!["workspace_id".into(), "task_id".into()],
					referenced_table: "tasks".into(),
					referenced_columns: vec!["workspace_id".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "task_runs_role_kind_check".into(),
					expression: "role_kind IN ('participant', 'goal_judge', 'dreaming')".into(),
				},
				Constraint::Check {
					name: "task_runs_phase_check".into(),
					expression: "phase IN ('ready', 'running', 'waiting_for_human', \
						'waiting_for_operation', 'retired', 'completed', 'stopped', 'failed')"
						.into(),
				},
				Constraint::Check {
					name: "task_runs_lease_check".into(),
					expression: "(lease_holder_worker_id IS NULL) = (lease_expires_at IS NULL) \
						AND (phase = 'running') = (lease_expires_at IS NOT NULL) \
						AND (phase <> 'running' OR execution_generation >= 1) \
						AND execution_generation >= 0"
						.into(),
				},
				Constraint::Check {
					name: "task_runs_wait_check".into(),
					expression: "phase NOT IN ('waiting_for_human', 'waiting_for_operation') \
						OR wait_reason IS NOT NULL"
						.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "task_runs".into(),
			name: "task_runs_live_image_digest".into(),
			columns: vec!["image_digest".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some(
				"phase NOT IN ('retired', 'completed', 'stopped', 'failed') AND image_digest IS NOT NULL"
					.into(),
			),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "task_runs".into(),
			name: "task_runs_ready".into(),
			columns: vec![
				"phase_changed_at".into(),
				"workspace_id".into(),
				"id".into(),
			],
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
			name: "task_runs_leases".into(),
			columns: vec![
				"lease_expires_at".into(),
				"workspace_id".into(),
				"id".into(),
			],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("phase = 'running'".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "task_runs".into(),
			name: "task_runs_waits".into(),
			columns: vec!["workspace_id".into(), "wait_key".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("wait_key IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// An Agent version that a Run made for its own Task. It ends with the Task. A person who
		// wants to keep it saves it to the Tenant Registry as a row of `tenant_agents`.
		.add_operation(Operation::CreateTable {
			name: "task_specialists".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("workspace_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("task_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("agent_id", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("agent_version", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("definition", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("created_by_run_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("created_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
			],
			constraints: vec![
				Constraint::Unique {
					name: "task_specialists_version_key".into(),
					columns: vec![
						"workspace_id".into(),
						"task_id".into(),
						"agent_id".into(),
						"agent_version".into(),
					],
				},
				Constraint::ForeignKey {
					name: "task_specialists_workspace_fkey".into(),
					columns: vec!["workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "task_specialists_task_fkey".into(),
					columns: vec!["workspace_id".into(), "task_id".into()],
					referenced_table: "tasks".into(),
					referenced_columns: vec!["workspace_id".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "task_specialists_created_by_run_fkey".into(),
					columns: vec![
						"workspace_id".into(),
						"task_id".into(),
						"created_by_run_id".into(),
					],
					referenced_table: "task_runs".into(),
					referenced_columns: vec!["workspace_id".into(), "task_id".into(), "id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "task_specialists_definition_check".into(),
					expression: "agent_id <> '' AND agent_version <> '' \
						AND jsonb_typeof(definition) = 'object'"
						.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		// One need of a Task, whoever noticed it. A Run that asks for the same again joins
		// `requested_by_run_ids` and adds no demand. `need_sha256` is over the need without
		// differences of case and spacing, so equal needs meet on one key.
		.add_operation(Operation::CreateTable {
			name: "task_help_requests".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("workspace_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("task_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("goal_revision", FieldType::Integer).with_not_null(true),
				ColumnDefinition::new("agent_id", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("agent_version", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("need", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("need_sha256", FieldType::Text).with_not_null(true),
				ColumnDefinition::new(
					"requested_by_run_ids",
					FieldType::Array(Box::new(FieldType::Uuid)),
				)
				.with_not_null(true),
				ColumnDefinition::new("status", FieldType::Text)
					.with_not_null(true)
					.with_default(Some("'waiting'::text".to_owned())),
				ColumnDefinition::new("admitted_run_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("created_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "task_help_requests_workspace_fkey".into(),
					columns: vec!["workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "task_help_requests_goal_fkey".into(),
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
					name: "task_help_requests_admitted_fkey".into(),
					columns: vec![
						"workspace_id".into(),
						"task_id".into(),
						"admitted_run_id".into(),
					],
					referenced_table: "task_runs".into(),
					referenced_columns: vec!["workspace_id".into(), "task_id".into(), "id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "task_help_requests_status_check".into(),
					expression: "status IN ('waiting', 'admitted', 'dropped') \
						AND (status = 'admitted') = (admitted_run_id IS NOT NULL)"
						.into(),
				},
				Constraint::Check {
					name: "task_help_requests_need_check".into(),
					expression: "agent_id <> '' AND agent_version <> '' AND need <> '' \
						AND need_sha256 ~ '^(sha256:)?[0-9a-f]{64}$' \
						AND cardinality(requested_by_run_ids) >= 1 \
						AND array_position(requested_by_run_ids, NULL) IS NULL"
						.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "task_help_requests".into(),
			name: "task_help_requests_open_need_key".into(),
			columns: vec![
				"task_id".into(),
				"goal_revision".into(),
				"agent_id".into(),
				"need_sha256".into(),
			],
			unique: true,
			index_type: Some(IndexType::BTree),
			where_clause: Some("status = 'waiting'".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "task_help_requests".into(),
			name: "task_help_requests_demand".into(),
			columns: vec!["created_at".into(), "workspace_id".into(), "id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("status = 'waiting'".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "task_help_requests".into(),
			name: "task_help_requests_task".into(),
			columns: vec!["workspace_id".into(), "task_id".into(), "created_at".into()],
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
			sql: include_str!("sql/forward/0001_tasks_guards.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0001_tasks_guards.sql").into()),
		})
		// Reinhardt has no operation for row security. The text is `policy::enable`.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0001_tasks_policies.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0001_tasks_policies.sql").into()),
		})
}
