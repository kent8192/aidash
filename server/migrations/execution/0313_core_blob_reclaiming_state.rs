// reinhardt-migration-source: 1
// ORM state for core_blobs.reclaiming_token (#2015, ADR 0234).
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0313_core_blob_reclaiming_state", "execution")
		.add_dependency("execution", "0312_core_blob_reclaiming")
		.state_only(true)
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "core_blobs".into(),
			column: ColumnDefinition::new("reclaiming_token", FieldType::Uuid).with_not_null(false),
			mysql_options: None,
		})
}
