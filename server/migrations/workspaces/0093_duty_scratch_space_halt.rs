// reinhardt-migration-source: 1
// A Duty whose named Scratch Space was deleted, or whose Requester may no
// longer use it, stops as `scratch_space_unusable` (#1377).
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0093_duty_scratch_space_halt", "workspaces")
		.add_dependency("workspaces", "0092_thread_queue_limits_row_level_security")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::DropConstraintDefinition {
			table: "duties".into(),
			constraint: Constraint::Check {
				name: "duties_halt_check".into(),
				expression: "halt IS NULL OR halt IN ('paused', 'failures', 'requester_left', 'agent_version_unusable', 'thread_deleted', 'tenant_deleted')".into(),
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "duties".into(),
			constraint: Constraint::Check {
				name: "duties_halt_check".into(),
				expression: "halt IS NULL OR halt IN ('paused', 'failures', 'requester_left', 'agent_version_unusable', 'thread_deleted', 'scratch_space_unusable', 'tenant_deleted')".into(),
			},
		})
}
