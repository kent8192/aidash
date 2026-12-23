// reinhardt-migration-source: 1
// The digest of the request behind a keyed Record write (#1657). A repeat is
// compared with it and never with the stored data, which the caller may not read.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0158_record_write_digest", "workspaces")
		.add_dependency("workspaces", "0157_duty_script_tools_state")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "collection_record_versions".into(),
			column: ColumnDefinition::new("write_digest", FieldType::Text),
			mysql_options: None,
		})
}
