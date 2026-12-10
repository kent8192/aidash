// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0146_run_only_discovery_reads", "identity")
		.add_dependency("identity", "0135_topology_max_rounds")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "authorization_run_registry_reads".into(),
			column: ColumnDefinition::new("run_only", FieldType::Boolean)
				.with_not_null(true)
				.with_default(Some("false".into())),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "authorization_run_remote_reads".into(),
			column: ColumnDefinition::new("run_only", FieldType::Boolean)
				.with_not_null(true)
				.with_default(Some("false".into())),
			mysql_options: None,
		})
}
