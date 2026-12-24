// reinhardt-migration-source: 1
// ORM state for the columns 0163_duty_conductor added (#1659).
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0164_duty_conductor_state", "workspaces")
		.add_dependency("workspaces", "0163_duty_conductor")
		.state_only(true)
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "duties".into(),
			column: ColumnDefinition::new("conductor", FieldType::Boolean).with_not_null(true),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "duty_ticks".into(),
			column: ColumnDefinition::new("conductor", FieldType::Boolean).with_not_null(true),
			mysql_options: None,
		})
}
