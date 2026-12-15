// reinhardt-migration-source: 1
// A person owns the maximum rounds a Topology ring or loop may choose (ADR
// 0188). The Tenant Configurator or administrator sets it through the Tenant
// execution settings; the Conductor never chooses it. A Tenant with no row
// uses 32.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0135_topology_max_rounds", "identity")
		.add_dependency("identity", "0134_task_pod_capacity")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "tenant_execution_settings".into(),
			column: ColumnDefinition::new("topology_max_rounds", FieldType::Integer)
				.with_not_null(true)
				.with_default(Some("32".into())),
			mysql_options: None,
		})
}
