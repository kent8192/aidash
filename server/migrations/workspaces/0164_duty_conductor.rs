// reinhardt-migration-source: 1
// A Duty may hand its work to the Conductor (#1659): the target on the Duty, the
// mark on the tick whose result comes back, and the event that brings it. An event
// keeps when it reached its Task, since results are routed before older events. The
// ORM state is 0165.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0164_duty_conductor", "workspaces")
		.add_dependency("workspaces", "0163_duty_app_placement")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "duties".into(),
			column: ColumnDefinition::new("conductor", FieldType::Boolean)
				.with_not_null(true)
				.with_default(Some("false".into())),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "duty_ticks".into(),
			column: ColumnDefinition::new("conductor", FieldType::Boolean)
				.with_not_null(true)
				.with_default(Some("false".into())),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "duty_events".into(),
			column: ColumnDefinition::new("delivered_at", FieldType::TimestampTz),
			mysql_options: None,
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "duties".into(),
			constraint: Constraint::Check {
				name: "duties_conductor_check".into(),
				expression: "NOT conductor OR (agent_id IS NULL AND playbook IS NULL AND goal IS NOT NULL)".into(),
			},
		})
		.add_operation(Operation::DropConstraintDefinition {
			table: "duty_events".into(),
			constraint: Constraint::Check {
				name: "duty_events_source_check".into(),
				expression: "source IN ('webhook', 'duty_completed', 'node_event', 'watcher', 'topic', 'delayed', 'data_change')".into(),
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "duty_events".into(),
			constraint: Constraint::Check {
				name: "duty_events_source_check".into(),
				expression: "source IN ('webhook', 'duty_completed', 'node_event', 'watcher', 'topic', 'delayed', 'data_change', 'conductor_result')".into(),
			},
		})
}
