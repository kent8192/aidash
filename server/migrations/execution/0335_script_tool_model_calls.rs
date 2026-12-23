// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0335_script_tool_model_calls", "execution")
		.add_dependency("execution", "0334_drive_job_staging_state")
		.atomic(true)
		// The Script tool call a command credential belongs to. Its owner stays
		// the Run, so a revoked Run ends the command's traffic too.
		.add_operation(Operation::AddColumn {
			table: "workload_egress_credentials".into(),
			column: ColumnDefinition::new("invocation_id", FieldType::Uuid),
			mysql_options: None,
		})
		.add_operation(Operation::DropConstraintDefinition {
			table: "model_calls".into(),
			constraint: Constraint::Check {
				name: "model_calls_purpose".into(),
				expression: "purpose IN ('compaction_summary','memory_role','workbench_test','mcp_sampling','goal_judge','reopen_judge')".into(),
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "model_calls".into(),
			constraint: Constraint::Check {
				name: "model_calls_purpose".into(),
				expression: "purpose IN ('compaction_summary','memory_role','workbench_test','mcp_sampling','goal_judge','reopen_judge','script_tool')".into(),
			},
		})
}
