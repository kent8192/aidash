// reinhardt-migration-source: 1
// The Placement an app made a Duty from (#1657 d7, #1868 d16). It bounds what
// the Duty's Script tools read outside their Node. No foreign key: a Duty whose
// Placement was removed keeps the id, and so reads nothing there.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0163_duty_app_placement", "workspaces")
		.add_dependency("workspaces", "0162_app_trials")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "duties".into(),
			column: ColumnDefinition::new("app_placement_id", FieldType::Uuid),
			mysql_options: None,
		})
}
