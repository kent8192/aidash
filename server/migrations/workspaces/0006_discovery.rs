// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0006_discovery", "workspaces")
		.add_dependency("workspaces", "0005_duties")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "tenants".into(),
			column: ColumnDefinition::new("registry_proposals", FieldType::Jsonb)
				.with_not_null(true)
				.with_default(Some("'{}'::jsonb".to_owned())),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "workspaces".into(),
			column: ColumnDefinition::new("discovery_policy", FieldType::Jsonb)
				.with_not_null(true)
				.with_default(Some("'{}'::jsonb".to_owned())),
			mysql_options: None,
		})
}
