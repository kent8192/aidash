// reinhardt-migration-source: 1
// The tenant key, partial indexes and row policy of `duty_seats`, the halt of a
// Duty Seat whose Thread ended, and the event that brings a team's result to a
// standing Duty (#1659, ADR 0266).
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0167_duty_seats_rules", "workspaces")
		.add_dependency("workspaces", "0166_duty_seats")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::AddConstraintDefinition {
			table: "duty_seats".into(),
			constraint: Constraint::ForeignKey {
				name: "duty_seats_tenant_fkey".into(),
				columns: vec!["tenant".into()],
				referenced_table: "tenants".into(),
				referenced_columns: vec!["name".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "duty_seats".into(),
			name: "duty_seats_open_name".into(),
			columns: vec!["tenant".into(), "thread_id".into(), "name".into()],
			unique: true,
			index_type: Some(IndexType::BTree),
			where_clause: Some("ended_at IS NULL AND settled_at IS NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "duty_seats".into(),
			name: "duty_seats_unsettled".into(),
			columns: vec!["created_at".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("settled_at IS NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "duty_seats".into(),
			name: "duty_seats_duty".into(),
			columns: vec!["tenant".into(), "duty_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "duty_plan_waits".into(),
			name: "duty_plan_waits_behind".into(),
			columns: vec!["id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some(
				"after_seq IS NOT NULL AND caught_up_at IS NULL AND event_id IS NULL AND released_at IS NULL"
					.into(),
			),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// Row policies have no typed operation.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0167_duty_seats_rules.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0167_duty_seats_rules.sql").into()),
		})
		.add_operation(Operation::DropConstraintDefinition {
			table: "duties".into(),
			constraint: Constraint::Check {
				name: "duties_halt_check".into(),
				expression: "halt IS NULL OR halt IN ('paused', 'failures', 'requester_left', 'agent_version_unusable', 'playbook_unusable', 'thread_deleted', 'scratch_space_unusable', 'tenant_deleted')".into(),
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "duties".into(),
			constraint: Constraint::Check {
				name: "duties_halt_check".into(),
				expression: "halt IS NULL OR halt IN ('paused', 'failures', 'requester_left', 'agent_version_unusable', 'playbook_unusable', 'thread_deleted', 'thread_ended', 'scratch_space_unusable', 'tenant_deleted')".into(),
			},
		})
		.add_operation(Operation::DropConstraintDefinition {
			table: "duty_events".into(),
			constraint: Constraint::Check {
				name: "duty_events_source_check".into(),
				expression: "source IN ('webhook', 'duty_completed', 'node_event', 'watcher', 'topic', 'delayed', 'data_change', 'conductor_result')".into(),
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "duty_events".into(),
			constraint: Constraint::Check {
				name: "duty_events_source_check".into(),
				expression: "source IN ('webhook', 'duty_completed', 'node_event', 'watcher', 'topic', 'delayed', 'data_change', 'conductor_result', 'thread_result')".into(),
			},
		})
}
