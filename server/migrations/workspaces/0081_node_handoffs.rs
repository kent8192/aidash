// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0081_node_handoffs", "workspaces")
		.add_dependency("workspaces", "0080_duty_team_choice")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "tasks".into(),
			column: ColumnDefinition::new("node_handoff", FieldType::Jsonb),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "threads".into(),
			column: ColumnDefinition::new("incoming_admission", FieldType::Uuid).with_unique(true),
			mysql_options: None,
		})
}
