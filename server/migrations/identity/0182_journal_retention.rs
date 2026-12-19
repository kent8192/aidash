// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0182_journal_retention", "identity")
		.add_dependency("identity", "0181_merge_topology_and_model_relations")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "tenant_execution_settings".into(),
			column: ColumnDefinition::new("journal_archive", FieldType::Text).with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "tenant_execution_settings".into(),
			column: ColumnDefinition::new("journal_archive_days", FieldType::Integer)
				.with_not_null(false),
			mysql_options: None,
		})
}
