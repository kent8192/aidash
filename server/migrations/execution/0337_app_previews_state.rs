// reinhardt-migration-source: 1
// ORM state of 0336_app_previews: the nullable `placement_id` column on `core_previews`.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0337_app_previews_state", "execution")
		.add_dependency("execution", "0336_app_previews")
		.atomic(true)
		.state_only(true)
		.add_operation(Operation::AddColumn {
			table: "core_previews".into(),
			column: ColumnDefinition::new("placement_id", FieldType::Uuid),
			mysql_options: None,
		})
}
