// reinhardt-migration-source: 1
// Database-only checks, partial/unique indexes, pending-event data move, and
// retirement of duty_pending_events for durable event intake (#1656, ADR 0214).
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0140_durable_event_intake_checks", "workspaces")
		.add_dependency("workspaces", "0139_durable_event_intake")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::DropConstraintDefinition {
			table: "duty_triggers".into(),
			constraint: Constraint::Check {
				name: "duty_triggers_kind_check".into(),
				expression: "kind IN ('webhook', 'duty_completed', 'node_event') AND (kind = 'duty_completed') = (source_duty_id IS NOT NULL) AND source_duty_id IS DISTINCT FROM duty_id AND (from_node IS NULL OR kind = 'node_event')".into(),
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "duty_triggers".into(),
			constraint: Constraint::Check {
				name: "duty_triggers_kind_check".into(),
				expression: "kind IN ('webhook', 'duty_completed', 'node_event', 'topic') AND (kind = 'duty_completed') = (source_duty_id IS NOT NULL) AND source_duty_id IS DISTINCT FROM duty_id AND (from_node IS NULL OR kind = 'node_event') AND (kind = 'topic') = (node IS NOT NULL AND topic IS NOT NULL)".into(),
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "duty_triggers".into(),
			constraint: Constraint::Check {
				name: "duty_triggers_while_busy_check".into(),
				expression: "while_busy IN ('skip', 'all', 'latest_per_key') AND (while_busy <> 'latest_per_key' OR kind = 'topic')".into(),
			},
		})
		.add_operation(Operation::DropConstraintDefinition {
			table: "duty_events".into(),
			constraint: Constraint::Check {
				name: "duty_events_outcome_check".into(),
				expression: "outcome IN ('started', 'delivered', 'skipped', 'failed', 'routing', 'dropped', 'acted')".into(),
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "duty_events".into(),
			constraint: Constraint::Check {
				name: "duty_events_outcome_check".into(),
				expression: "outcome IN ('pending', 'superseded', 'filtered', 'started', 'delivered', 'skipped', 'failed', 'routing', 'dropped', 'acted')".into(),
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "duty_events".into(),
			constraint: Constraint::Check {
				name: "duty_events_source_check".into(),
				expression: "source IN ('webhook', 'duty_completed', 'node_event', 'watcher', 'topic', 'delayed')".into(),
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "duty_delayed_events".into(),
			constraint: Constraint::ForeignKey {
				name: "duty_delayed_events_tenant_fkey".into(),
				columns: vec!["tenant".into()],
				referenced_table: "tenants".into(),
				referenced_columns: vec!["name".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::Restrict,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "duty_delayed_events".into(),
			constraint: Constraint::Unique {
				name: "duty_delayed_events_key".into(),
				columns: vec![
					"tenant".into(),
					"node".into(),
					"topic".into(),
					"event_key".into(),
				],
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "duty_delayed_events".into(),
			constraint: Constraint::Check {
				name: "duty_delayed_events_payload_check".into(),
				expression: "octet_length(payload::text) <= 1048576".into(),
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "duty_delayed_events".into(),
			constraint: Constraint::Check {
				name: "duty_delayed_events_depth_check".into(),
				expression: "chain_depth >= 0".into(),
			},
		})
		// Reinhardt has no typed operation to migrate rows from duty_pending_events into duty_events.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0140_durable_event_intake_move.sql").to_owned(),
			reverse_sql: Some(
				include_str!("sql/backward/0140_durable_event_intake_move.sql").to_owned(),
			),
		})
		// Reinhardt has no typed operation for PostgreSQL row-level security policies.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0140_durable_event_intake_pending_policy.sql").to_owned(),
			reverse_sql: Some(
				include_str!("sql/backward/0140_durable_event_intake_pending_policy.sql")
					.to_owned(),
			),
		})
		.add_operation(Operation::DropTable {
			name: "duty_pending_events".into(),
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "duty_events".into(),
			name: "duty_events_by_duty".into(),
			columns: vec!["tenant".into(), "duty_id".into(), "seq".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "duty_events".into(),
			name: "duty_events_payload_bytes".into(),
			columns: vec!["tenant".into(), "payload_bytes".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "duty_delayed_events".into(),
			name: "duty_delayed_events_due".into(),
			columns: vec!["deliver_at".into(), "id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "duty_delayed_events".into(),
			name: "duty_delayed_events_payload_bytes".into(),
			columns: vec!["tenant".into(), "payload_bytes".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "duty_events".into(),
			name: "duty_events_pending_duty_seq".into(),
			columns: vec!["tenant".into(), "duty_id".into(), "seq".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("outcome = 'pending'".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "duty_events".into(),
			name: "duty_events_pending_retry".into(),
			columns: vec!["next_retry_at".into(), "seq".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("outcome = 'pending' AND next_retry_at IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "duty_events".into(),
			name: "duty_events_event_id_uniq".into(),
			columns: vec!["tenant".into(), "duty_id".into(), "event_id".into()],
			unique: true,
			index_type: Some(IndexType::BTree),
			where_clause: Some("redelivered_from IS NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "duty_triggers".into(),
			name: "duty_triggers_topic_lookup".into(),
			columns: vec!["tenant".into(), "node".into(), "topic".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("kind = 'topic'".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
}
