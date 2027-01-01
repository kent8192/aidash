// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0010_run_environments", "execution")
		.add_dependency("execution", "0009_core_nats_notices_and_peer_wait")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "task_runs".into(),
			column: ColumnDefinition::new("paused_at", FieldType::TimestampTz)
				.with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::CreateTable {
			name: "execution_pods".into(),
			columns: vec![
				ColumnDefinition::new("run_id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("workspace_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("task_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("pod_generation", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("execution_generation", FieldType::BigInteger)
					.with_not_null(true),
				ColumnDefinition::new("bound_execution_generation", FieldType::BigInteger)
					.with_not_null(false),
				ColumnDefinition::new("retire_through", FieldType::BigInteger)
					.with_not_null(false),
				ColumnDefinition::new("state", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("pod_uid", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("node", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("image", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("runtime", FieldType::Text)
					.with_not_null(true)
					.with_default(Some("'gvisor'".to_owned())),
				ColumnDefinition::new("idle_since", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("release_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("replacements", FieldType::Integer)
					.with_not_null(true)
					.with_default(Some("0".to_owned())),
				ColumnDefinition::new("reason", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("replaced_reason", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "execution_pods_workspace_fkey".into(),
					columns: vec!["workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "execution_pods_run_fkey".into(),
					columns: vec!["workspace_id".into(), "task_id".into(), "run_id".into()],
					referenced_table: "task_runs".into(),
					referenced_columns: vec!["workspace_id".into(), "task_id".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "execution_pods_generations_check".into(),
					expression: "pod_generation > 0 AND execution_generation > 0 \
						AND replacements >= 0 \
						AND (bound_execution_generation IS NULL \
							OR (bound_execution_generation > 0 AND bound_execution_generation <= execution_generation)) \
						AND (retire_through IS NULL \
							OR (retire_through > 0 AND retire_through < pod_generation))"
						.into(),
				},
				Constraint::Check {
					name: "execution_pods_state_check".into(),
					expression: "state IN ('starting', 'running', 'idle', 'releasing', 'gone')"
						.into(),
				},
				Constraint::Check {
					name: "execution_pods_runtime_check".into(),
					expression: "runtime IN ('gvisor', 'micro_vm')".into(),
				},
				Constraint::Check {
					name: "execution_pods_reason_check".into(),
					expression: "reason IN ('created', 'reused', 'lease_ended', 'idle_expired', \
						'resource_pressure', 'paused', 'run_ended', 'save_failed', \
						'termination_unconfirmed', 'pod_lost', 'out_of_memory', 'evicted', \
						'image_revoked', 'helper_incompatible')"
						.into(),
				},
				Constraint::Check {
					name: "execution_pods_replaced_reason_check".into(),
					expression: "replaced_reason IS NULL OR replaced_reason IN ('created', 'reused', \
						'lease_ended', 'idle_expired', 'resource_pressure', 'paused', 'run_ended', \
						'save_failed', 'termination_unconfirmed', 'pod_lost', 'out_of_memory', \
						'evicted', 'image_revoked', 'helper_incompatible')"
						.into(),
				},
				Constraint::Check {
					name: "execution_pods_idle_check".into(),
					expression: "state <> 'idle' OR (idle_since IS NOT NULL AND release_at IS NOT NULL)"
						.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "execution_pods".into(),
			name: "execution_pods_due".into(),
			columns: vec!["release_at".into(), "workspace_id".into(), "run_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("state IN ('idle', 'releasing')".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "execution_pods".into(),
			name: "execution_pods_workspace_task".into(),
			columns: vec!["workspace_id".into(), "task_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateTable {
			name: "run_package_events".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("workspace_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("task_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("run_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("change", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("manager", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("package_name", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("previous_version", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("version", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("source", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("recorded_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "run_package_events_workspace_fkey".into(),
					columns: vec!["workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "run_package_events_run_fkey".into(),
					columns: vec!["workspace_id".into(), "task_id".into(), "run_id".into()],
					referenced_table: "task_runs".into(),
					referenced_columns: vec!["workspace_id".into(), "task_id".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "run_package_events_change_check".into(),
					expression: "change IN ('installed', 'upgraded', 'removed')".into(),
				},
				Constraint::Check {
					name: "run_package_events_manager_check".into(),
					expression: "manager IN ('dpkg', 'apk', 'rpm')".into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "run_package_events".into(),
			name: "run_package_events_run_recorded".into(),
			columns: vec![
				"workspace_id".into(),
				"run_id".into(),
				"recorded_at".into(),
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
		// Reinhardt has no operation for forced row security (policy::enable).
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0010_run_environments_policies.sql").into(),
			reverse_sql: Some(
				include_str!("sql/backward/0010_run_environments_policies.sql").into(),
			),
		})
		// Reinhardt has no operation to alter an existing CHECK constraint in place.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0010_run_environments.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0010_run_environments.sql").into()),
		})
}
