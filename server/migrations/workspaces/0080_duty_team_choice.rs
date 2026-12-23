// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0080_duty_team_choice", "workspaces")
		.add_dependency("workspaces", "0079_duty_topology")
		.atomic(true)
		.add_operation(Operation::AlterColumn {
			table: "duties".into(),
			column: "agent_id".into(),
			old_definition: Some(
				ColumnDefinition::new("agent_id", FieldType::Text).with_not_null(true),
			),
			new_definition: ColumnDefinition::new("agent_id", FieldType::Text),
			mysql_options: None,
		})
		.add_operation(Operation::AlterColumn {
			table: "duties".into(),
			column: "agent_version".into(),
			old_definition: Some(
				ColumnDefinition::new("agent_version", FieldType::Text).with_not_null(true),
			),
			new_definition: ColumnDefinition::new("agent_version", FieldType::Text),
			mysql_options: None,
		})
}
