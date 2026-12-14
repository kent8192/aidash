// reinhardt-migration-source: 1
// A Duty whose Playbook version was recalled stops as `playbook_unusable`
// (contract section 8). The new halt tells its Requester, like every stop
// nobody chose.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0098_duty_playbook_halt", "workspaces")
		.add_dependency("workspaces", "0097_playbooks")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::DropConstraintDefinition {
			table: "duties".into(),
			constraint: Constraint::Check {
				name: "duties_halt_check".into(),
				expression: "halt IS NULL OR halt IN ('paused', 'failures', 'requester_left', 'agent_version_unusable', 'thread_deleted', 'scratch_space_unusable', 'tenant_deleted')".into(),
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "duties".into(),
			constraint: Constraint::Check {
				name: "duties_halt_check".into(),
				expression: "halt IS NULL OR halt IN ('paused', 'failures', 'requester_left', 'agent_version_unusable', 'playbook_unusable', 'thread_deleted', 'scratch_space_unusable', 'tenant_deleted')".into(),
			},
		})
}
