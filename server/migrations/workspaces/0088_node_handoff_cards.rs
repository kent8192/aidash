// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0088_node_handoff_cards", "workspaces")
		.add_dependency("workspaces", "0087_task_plan_revisions")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "tasks".into(),
			column: ColumnDefinition::new("node_handoff_card_id", FieldType::Uuid),
			mysql_options: None,
		})
}
