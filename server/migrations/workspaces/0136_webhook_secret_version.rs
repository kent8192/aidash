// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0136_webhook_secret_version", "workspaces")
		.add_dependency("workspaces", "0095_drop_unreadable_topologies")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "duty_triggers".into(),
			column: ColumnDefinition::new("webhook_secret_version", FieldType::Text)
				.with_not_null(false),
			mysql_options: None,
		})
}
