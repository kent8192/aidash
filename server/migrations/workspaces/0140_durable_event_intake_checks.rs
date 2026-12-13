// reinhardt-migration-source: 1
// Database-only checks, partial/unique indexes, pending-event data move, and
// retirement of duty_pending_events for durable event intake (#1656, ADR 0214).
use reinhardt::db::migrations::prelude::*;

fn partial_index(
	table: &str,
	name: &str,
	columns: &[&str],
	unique: bool,
	where_clause: &str,
) -> Operation {
	Operation::CreateNamedIndex {
		table: table.into(),
		name: name.into(),
		columns: columns.iter().map(|c| (*c).to_owned()).collect(),
		unique,
		index_type: Some(IndexType::BTree),
		where_clause: Some(where_clause.into()),
		concurrently: false,
		expressions: None,
		mysql_options: None,
		operator_class: None,
	}
}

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
		.add_operation(partial_index(
			"duty_events",
			"duty_events_pending_duty_seq",
			&["tenant", "duty_id", "seq"],
			false,
			"outcome = 'pending'",
		))
		.add_operation(partial_index(
			"duty_events",
			"duty_events_pending_retry",
			&["next_retry_at", "seq"],
			false,
			"outcome = 'pending' AND next_retry_at IS NOT NULL",
		))
		.add_operation(partial_index(
			"duty_events",
			"duty_events_event_id_uniq",
			&["tenant", "duty_id", "event_id"],
			true,
			"redelivered_from IS NULL",
		))
		.add_operation(partial_index(
			"duty_triggers",
			"duty_triggers_topic_lookup",
			&["tenant", "node", "topic"],
			false,
			"kind = 'topic'",
		))
}
