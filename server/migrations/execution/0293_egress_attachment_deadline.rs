// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0293_egress_attachment_deadline", "execution")
		.add_dependency("execution", "0292_egress_service_version")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "egress_requests".into(),
			column: ColumnDefinition::new("attachment_deadline", FieldType::TimestampTz),
			mysql_options: None,
		})
}
