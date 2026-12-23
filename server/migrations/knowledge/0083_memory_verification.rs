// reinhardt-migration-source: 1
//! Clearing verification preserves the original confirmation and wording.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0083_memory_verification", "knowledge")
		.add_dependency("knowledge", "0082_merge_drive_and_tenant_dreaming")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "memory_amendments".into(),
			column: ColumnDefinition::new("cleared_at", FieldType::TimestampTz)
				.with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "memory_amendments".into(),
			column: ColumnDefinition::new("cleared_by", FieldType::Text).with_not_null(false),
			mysql_options: None,
		})
}
