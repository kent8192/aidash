// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0292_egress_service_version", "execution")
		.add_dependency("execution", "0291_journal_tenant_roots")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "egress_requests".into(),
			column: ColumnDefinition::new("service_version", FieldType::Text),
			mysql_options: None,
		})
}
