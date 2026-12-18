// reinhardt-migration-source: 1
// A person's time zone and a Tenant's default time zone (#1867). Both start
// absent: a person's is recorded at their next sign-in in a browser, and an
// absent Tenant default reads as UTC.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0186_time_zones", "identity")
		.add_dependency("identity", "0181_merge_topology_and_model_relations")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "dashboard_identities".into(),
			column: ColumnDefinition::new("time_zone", FieldType::Text),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "tenants".into(),
			column: ColumnDefinition::new("default_time_zone", FieldType::Text),
			mysql_options: None,
		})
}
