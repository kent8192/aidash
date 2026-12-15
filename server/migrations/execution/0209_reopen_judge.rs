// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0209_reopen_judge", "execution")
		.add_dependency("execution", "0208_dependency_outages_state")
		.atomic(true)
		.add_operation(Operation::DropConstraintDefinition {
			table: "model_calls".into(),
			constraint: Constraint::Check {
				name: "model_calls_purpose".into(),
				expression: "purpose IN ('compaction_summary','memory_role','workbench_test','mcp_sampling','goal_judge')".into(),
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "model_calls".into(),
			constraint: Constraint::Check {
				name: "model_calls_purpose".into(),
				expression: "purpose IN ('compaction_summary','memory_role','workbench_test','mcp_sampling','goal_judge','reopen_judge')".into(),
			},
		})
}
