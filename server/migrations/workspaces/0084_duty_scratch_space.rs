// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0084_duty_scratch_space", "workspaces")
		.add_dependency("workspaces", "0083_thread_root_failed_at")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "duties".into(),
			column: ColumnDefinition::new("scratch_space_id", FieldType::Uuid),
			mysql_options: None,
		})
}
